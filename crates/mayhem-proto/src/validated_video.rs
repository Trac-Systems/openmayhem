//! Inline MP4 source-frame accounting without relying on caller-supplied frame counts.

use std::io::Cursor;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use symphonia::core::codecs::video::well_known::CODEC_ID_H264;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::default::formats::IsoMp4Reader;

pub const QWEN4_NATIVE_MODEL_ID: &str = "KitaniAI/Qwen4-35B-A3B-Uncensored";

type Mp4Result<T> = Result<T, &'static str>;
const INVALID_BOX: &str = "video.data contains an invalid MP4 box";
const MAX_BOXES_PER_CONTAINER: usize = 4096;
const MAX_VIDEO_BYTES: u64 = 64 * 1024 * 1024;
const MAX_VIDEO_FRAME_PIXELS: u64 = 8_294_400;
const MAX_VIDEO_SOURCE_FRAMES: u64 = 1024;
const MAX_SOURCE_RGB_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Mp4Box<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

pub fn validated_qwen4_inline_video(
    video: &Value,
    max_bytes: u64,
    max_frames: u64,
) -> Mp4Result<(u64, u64)> {
    let video = video.as_object().ok_or("Qwen4 video must be an object")?;
    if video.contains_key("fps") || video.contains_key("num_frames") {
        return Err(
            "Qwen4 video uses runtime sampling and does not accept video.fps or video.num_frames",
        );
    }
    if video
        .keys()
        .any(|key| !matches!(key.as_str(), "data" | "content_type"))
    {
        return Err("Qwen4 video accepts only inline data and content_type");
    }
    if video.get("content_type").and_then(Value::as_str) != Some("video/mp4") {
        return Err("Qwen4 video.content_type must be video/mp4");
    }
    let encoded = video
        .get("data")
        .and_then(Value::as_str)
        .ok_or("video.data is required")?;
    let max_bytes = max_bytes.min(MAX_VIDEO_BYTES);
    let max_encoded_bytes = max_bytes.div_ceil(3) * 4;
    if encoded.len() as u64 > max_encoded_bytes {
        return Err("video.data exceeds the inline video byte limit");
    }
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|_| "video.data contains invalid base64")?;
    if decoded.len() as u64 > max_bytes {
        return Err("video.data exceeds the inline video byte limit");
    }
    let frames = mp4_video_source_frames(&decoded, max_frames.min(MAX_VIDEO_SOURCE_FRAMES))?;
    Ok((decoded.len() as u64, frames))
}

fn mp4_video_source_frames(data: &[u8], max_frames: u64) -> Mp4Result<u64> {
    let boxes = mp4_boxes(data)?;
    find_box(&boxes, b"ftyp")?;
    if !boxes
        .iter()
        .any(|entry| &entry.kind == b"mdat" && !entry.payload.is_empty())
    {
        return Err("video.data contains no MP4 media data");
    }
    let movie = mp4_boxes(find_box(&boxes, b"moov")?)?;
    let mut video_track = None;
    for track in movie.iter().filter(|entry| &entry.kind == b"trak") {
        let track = mp4_boxes(track.payload)?;
        let media = mp4_boxes(find_box(&track, b"mdia")?)?;
        let handler = find_box(&media, b"hdlr")?;
        if handler.get(8..12) != Some(b"vide") {
            continue;
        }
        if video_track.is_some() {
            return Err("video.data must contain a single MP4 video track");
        }
        let header = find_box(&track, b"tkhd")?;
        let id_offset = match header.first() {
            Some(0) => 12,
            Some(1) => 20,
            _ => return Err(INVALID_BOX),
        };
        let media_info = mp4_boxes(find_box(&media, b"minf")?)?;
        let samples = mp4_boxes(find_box(&media_info, b"stbl")?)?;
        video_track = Some((read_u32(header, id_offset)?, sample_table_frames(&samples)?));
    }
    let (track_id, mut count) = video_track.ok_or("video.data contains no MP4 video track")?;
    if count > max_frames {
        return Err("video.data exceeds the source video frame limit");
    }
    for fragment in boxes.iter().filter(|entry| &entry.kind == b"moof") {
        for track in mp4_boxes(fragment.payload)?
            .iter()
            .filter(|entry| &entry.kind == b"traf")
        {
            let track = mp4_boxes(track.payload)?;
            if read_u32(find_box(&track, b"tfhd")?, 4)? != track_id {
                continue;
            }
            for run in track.iter().filter(|entry| &entry.kind == b"trun") {
                count = count
                    .checked_add(track_run_frames(run.payload)?)
                    .ok_or(INVALID_BOX)?;
                if count > max_frames {
                    return Err("video.data exceeds the source video frame limit");
                }
            }
        }
    }
    if count == 0 {
        return Err("video.data contains no MP4 video samples");
    }
    // Inspect the codec and dimensions with the existing media demuxer. Do not
    // read packets, where MP4 sample sizes can drive allocations before I/O.
    let stream = MediaSourceStream::new(Box::new(Cursor::new(data)), Default::default());
    let reader = IsoMp4Reader::try_new(stream, FormatOptions::default())
        .map_err(|_| "video.data is not a valid MP4")?;
    let codec = reader
        .tracks()
        .iter()
        .filter_map(|track| track.codec_params.as_ref()?.video())
        .next()
        .ok_or("video.data contains no supported MP4 video track")?;
    if codec.codec != CODEC_ID_H264 {
        return Err("video.data must contain H.264 video in an MP4 container");
    }
    let pixels =
        u64::from(codec.width.unwrap_or_default()) * u64::from(codec.height.unwrap_or_default());
    if pixels == 0 || pixels > MAX_VIDEO_FRAME_PIXELS {
        return Err("video.data exceeds the source video pixel limit");
    }
    if count * pixels * 3 > MAX_SOURCE_RGB_BYTES {
        return Err("video.data exceeds the source video RGB frame budget");
    }
    Ok(count)
}

fn sample_table_frames(boxes: &[Mp4Box<'_>]) -> Mp4Result<u64> {
    let mut tables = boxes
        .iter()
        .filter(|entry| matches!(&entry.kind, b"stsz" | b"stz2"));
    let table = tables
        .next()
        .ok_or("MP4 video track is missing its sample size table")?;
    if tables.next().is_some() {
        return Err(INVALID_BOX);
    }
    let unit_bits = if &table.kind == b"stsz" {
        if read_u32(table.payload, 4)? == 0 {
            32
        } else {
            0
        }
    } else {
        match table.payload.get(7) {
            Some(size @ (4 | 8 | 16)) => u64::from(*size),
            _ => return Err(INVALID_BOX),
        }
    };
    let count = u64::from(read_u32(table.payload, 8)?);
    require_table_len(table.payload, 12, (count * unit_bits).div_ceil(8))?;
    let timing = find_box(boxes, b"stts")?;
    let entries = u64::from(read_u32(timing, 4)?);
    require_table_len(timing, 8, entries * 8)?;
    let timed_count = timing[8..].chunks_exact(8).try_fold(0u64, |total, entry| {
        total
            .checked_add(u64::from(read_u32(entry, 0)?))
            .ok_or(INVALID_BOX)
    })?;
    if count != timed_count {
        return Err("MP4 video sample size and timing tables disagree");
    }
    Ok(count)
}

fn track_run_frames(payload: &[u8]) -> Mp4Result<u64> {
    let flags = read_u32(payload, 0)? & 0x00ff_ffff;
    let count = u64::from(read_u32(payload, 4)?);
    let fixed = 8 + u64::from((flags & 0x000005).count_ones()) * 4;
    let per_sample = u64::from((flags & 0x000f00).count_ones()) * 4;
    require_table_len(payload, fixed, count * per_sample)?;
    Ok(count)
}

fn require_table_len(payload: &[u8], header: u64, contents: u64) -> Mp4Result<()> {
    if u64::try_from(payload.len()).ok() != Some(header + contents) {
        return Err(INVALID_BOX);
    }
    Ok(())
}

fn find_box<'a>(boxes: &[Mp4Box<'a>], kind: &[u8; 4]) -> Mp4Result<&'a [u8]> {
    let mut matching = boxes.iter().filter(|entry| &entry.kind == kind);
    let entry = matching.next().ok_or(INVALID_BOX)?;
    if matching.next().is_some() {
        return Err(INVALID_BOX);
    }
    Ok(entry.payload)
}

fn mp4_boxes(mut data: &[u8]) -> Mp4Result<Vec<Mp4Box<'_>>> {
    let mut boxes = Vec::new();
    while !data.is_empty() {
        if boxes.len() == MAX_BOXES_PER_CONTAINER {
            return Err("video.data contains too many MP4 boxes");
        }
        let size = read_u32(data, 0)?;
        let kind = data
            .get(4..8)
            .ok_or(INVALID_BOX)?
            .try_into()
            .map_err(|_| INVALID_BOX)?;
        let (size, header) = match size {
            0 => (data.len(), 8),
            1 => {
                let bytes = data
                    .get(8..16)
                    .ok_or(INVALID_BOX)?
                    .try_into()
                    .map_err(|_| INVALID_BOX)?;
                (
                    usize::try_from(u64::from_be_bytes(bytes)).map_err(|_| INVALID_BOX)?,
                    16,
                )
            }
            size => (usize::try_from(size).map_err(|_| INVALID_BOX)?, 8),
        };
        let payload = data.get(header..size).ok_or(INVALID_BOX)?;
        boxes.push(Mp4Box { kind, payload });
        data = &data[size..];
    }
    Ok(boxes)
}

fn read_u32(data: &[u8], offset: usize) -> Mp4Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or(INVALID_BOX)?
        .try_into()
        .map_err(|_| INVALID_BOX)?;
    Ok(u32::from_be_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qwen4_fragmented_clip_admits_verified_source_frames_only() {
        let canary: Value = serde_json::from_str(include_str!(
            "../../../catalog/canaries/canary-qwen4-35b-a3b-uncensored-nvfp4-v1.json"
        ))
        .unwrap();
        let prompt = canary["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|prompt| prompt["id"] == "qwen4-video-understanding")
            .unwrap();
        let mut video = prompt["messages"][0]["content"][1]["video"].clone();
        let source = STANDARD.decode(video["data"].as_str().unwrap()).unwrap();
        assert_eq!(
            validated_qwen4_inline_video(&video, 64 * 1024, 16),
            Ok((source.len() as u64, 16))
        );
        assert!(validated_qwen4_inline_video(&video, source.len() as u64 - 1, 16).is_err());
        assert!(validated_qwen4_inline_video(&video, 64 * 1024, 15).is_err());
        video["num_frames"] = serde_json::json!(1);
        assert!(validated_qwen4_inline_video(&video, 64 * 1024, 16).is_err());
        assert!(mp4_video_source_frames(&source[..source.len() - 4], 16).is_err());
        let mut corrupt = source.clone();
        let run = source.windows(4).position(|word| word == b"trun").unwrap();
        corrupt[run + 8..run + 12].copy_from_slice(&1u32.to_be_bytes());
        assert!(mp4_video_source_frames(&corrupt, 16).is_err());
    }

    #[test]
    fn qwen4_video_calibration_uses_the_inline_mp4_companion() {
        let surface: Value = serde_json::from_str(include_str!(
            "../../../catalog/drafts/qwen4-35b-a3b-uncensored/model-surface.json"
        ))
        .unwrap();
        let contract = surface["adapter"]["endpoint_families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["family"] == crate::ENDPOINT_HF_MULTIMODAL_CHAT)
            .unwrap();
        let contract = serde_json::from_value(contract.clone()).unwrap();
        let cases = crate::generate_endpoint_calibration_cases(&contract).unwrap();
        let video_case = cases
            .iter()
            .find(|case| {
                case.expect_accept && case.mutations.iter().any(|mutation| {
                    mutation.path == "messages.content.type"
                        && matches!(
                            &mutation.value,
                            crate::EndpointCalibrationValue::Literal { value } if value == "video"
                        )
                })
            })
            .unwrap();
        for field in ["data", "content_type"] {
            assert!(video_case
                .attributes
                .contains(&format!("messages.content.video.{field}")));
        }
        for field in ["fps", "num_frames", "frames"] {
            assert!(!video_case
                .attributes
                .contains(&format!("messages.content.video.{field}")));
        }
    }
}
