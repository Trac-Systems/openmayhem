//! Inline MP4 source-frame accounting without relying on caller-supplied frame counts.

use std::collections::BTreeSet;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;

pub const QWEN4_NATIVE_MODEL_ID: &str = "KitaniAI/Qwen4-35B-A3B-Uncensored";

pub const QWEN4_INFERNIX_MODEL_ID: &str = "rororova/Qwen4-35B-A3B-Uncensored";

pub fn is_native_qwen4(model: &str) -> bool {
    matches!(model, QWEN4_NATIVE_MODEL_ID | QWEN4_INFERNIX_MODEL_ID)
}

pub const DEEPSEEK_V41_NATIVE_MODEL_ID: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1017";

pub const DEEPSEEK_V41_1214_NATIVE_MODEL_ID: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1214";

/// Only these catalog identities have qualified native DeepSeek usage accounting.
pub fn is_native_deepseek_v41(model: &str) -> bool {
    matches!(model, DEEPSEEK_V41_NATIVE_MODEL_ID | DEEPSEEK_V41_1214_NATIVE_MODEL_ID)
}

pub fn uses_inline_mp4_frame_count(model: &str) -> bool {
    is_native_qwen4(model) || is_native_deepseek_v41(model)
}

type Mp4Result<T> = Result<T, &'static str>;
const INVALID_BOX: &str = "video.data contains an invalid MP4 box";
const MAX_BOXES_PER_CONTAINER: usize = 4096;
const MAX_BOXES_PER_VIDEO: usize = 16_384;
const MAX_VIDEO_BYTES: u64 = 64 * 1024 * 1024;
const MAX_VIDEO_FRAME_PIXELS: u64 = 8_294_400;
const MAX_VIDEO_SOURCE_FRAMES: u64 = 1024;
const MAX_SOURCE_RGB_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Mp4Box<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

pub fn validated_inline_mp4_video(
    video: &Value,
    max_bytes: u64,
    max_frames: u64,
) -> Mp4Result<(u64, u64)> {
    let video = video.as_object().ok_or("inline video must be an object")?;
    if video.contains_key("fps") || video.contains_key("num_frames") {
        return Err(
            "inline video uses runtime sampling and does not accept video.fps or video.num_frames",
        );
    }
    if video
        .keys()
        .any(|key| !matches!(key.as_str(), "data" | "content_type"))
    {
        return Err("inline video accepts only inline data and content_type");
    }
    if video.get("content_type").and_then(Value::as_str) != Some("video/mp4") {
        return Err("inline video.content_type must be video/mp4");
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
    let mut remaining_boxes = MAX_BOXES_PER_VIDEO;
    let boxes = mp4_boxes(data, &mut remaining_boxes)?;
    let file_type = find_box(&boxes, b"ftyp")?;
    if file_type.len() < 8 || file_type.len() % 4 != 0 {
        return Err(INVALID_BOX);
    }
    if !boxes
        .iter()
        .any(|entry| &entry.kind == b"mdat" && !entry.payload.is_empty())
    {
        return Err("video.data contains no MP4 media data");
    }
    let movie = mp4_boxes(find_box(&boxes, b"moov")?, &mut remaining_boxes)?;
    let mut track_ids = BTreeSet::new();
    let mut video_track = None;
    for track in movie.iter().filter(|entry| &entry.kind == b"trak") {
        let track = mp4_boxes(track.payload, &mut remaining_boxes)?;
        let header = find_box(&track, b"tkhd")?;
        let id_offset = match header.first() {
            Some(0) => 12,
            Some(1) => 20,
            _ => return Err(INVALID_BOX),
        };
        let track_id = read_u32(header, id_offset)?;
        if track_id == 0 || !track_ids.insert(track_id) {
            return Err("video.data contains an invalid or duplicate MP4 track ID");
        }
        let media = mp4_boxes(find_box(&track, b"mdia")?, &mut remaining_boxes)?;
        let handler = find_box(&media, b"hdlr")?.get(8..12).ok_or(INVALID_BOX)?;
        if handler != b"vide" {
            continue;
        }
        if video_track.is_some() {
            return Err("video.data must contain a single MP4 video track");
        }
        let media_info = mp4_boxes(find_box(&media, b"minf")?, &mut remaining_boxes)?;
        let samples = mp4_boxes(find_box(&media_info, b"stbl")?, &mut remaining_boxes)?;
        let count = sample_table_frames(&samples, max_frames)?;
        let pixels = avc_sample_entry_pixels(find_box(&samples, b"stsd")?, &mut remaining_boxes)?;
        video_track = Some((track_id, count, pixels));
    }
    let (track_id, mut count, pixels) =
        video_track.ok_or("video.data contains no MP4 video track")?;
    for fragment in boxes.iter().filter(|entry| &entry.kind == b"moof") {
        for track in mp4_boxes(fragment.payload, &mut remaining_boxes)?
            .iter()
            .filter(|entry| &entry.kind == b"traf")
        {
            let track = mp4_boxes(track.payload, &mut remaining_boxes)?;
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
    if count * pixels * 3 > MAX_SOURCE_RGB_BYTES {
        return Err("video.data exceeds the source video RGB frame budget");
    }
    Ok(count)
}

fn avc_sample_entry_pixels(stsd: &[u8], remaining_boxes: &mut usize) -> Mp4Result<u64> {
    if read_u32(stsd, 0)? != 0 || read_u32(stsd, 4)? != 1 {
        return Err("MP4 video track must have one sample description");
    }
    let entries = mp4_boxes(&stsd[8..], remaining_boxes)?;
    let [entry] = entries.as_slice() else {
        return Err(INVALID_BOX);
    };
    if &entry.kind != b"avc1" {
        return Err("video.data must contain H.264 video in an MP4 container");
    }
    // The sample entry's fixed visual header ends at byte 78. Opaque codec
    // data after it must never be passed to a general demuxer during admission.
    let extensions = entry.payload.get(78..).ok_or(INVALID_BOX)?;
    let extensions = mp4_boxes(extensions, remaining_boxes)?;
    let avcc = find_box(&extensions, b"avcC")?;
    if !(7..=1024).contains(&avcc.len()) || avcc[0] != 1 {
        return Err("MP4 video track contains an invalid AVC configuration");
    }
    let dimensions = read_u32(entry.payload, 24)?;
    let pixels = u64::from(dimensions >> 16) * u64::from(dimensions & 0xffff);
    if pixels == 0 || pixels > MAX_VIDEO_FRAME_PIXELS {
        return Err("video.data exceeds the source video pixel limit");
    }
    Ok(pixels)
}

fn sample_table_frames(boxes: &[Mp4Box<'_>], max_frames: u64) -> Mp4Result<u64> {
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
    if count > max_frames {
        return Err("video.data exceeds the source video frame limit");
    }
    require_table_len(table.payload, 12, (count * unit_bits).div_ceil(8))?;
    let timing = find_box(boxes, b"stts")?;
    let entries = u64::from(read_u32(timing, 4)?);
    if entries > count {
        return Err("MP4 video sample size and timing tables disagree");
    }
    require_table_len(timing, 8, entries * 8)?;
    let timed_count = timing[8..].chunks_exact(8).try_fold(0u64, |total, entry| {
        let samples = u64::from(read_u32(entry, 0)?);
        if samples == 0 || samples > count - total {
            return Err("MP4 video sample size and timing tables disagree");
        }
        Ok(total + samples)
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

fn mp4_boxes<'a>(mut data: &'a [u8], remaining_boxes: &mut usize) -> Mp4Result<Vec<Mp4Box<'a>>> {
    let mut boxes = Vec::new();
    while !data.is_empty() {
        if boxes.len() == MAX_BOXES_PER_CONTAINER || *remaining_boxes == 0 {
            return Err("video.data contains too many MP4 boxes");
        }
        *remaining_boxes -= 1;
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

    fn canary_video() -> Value {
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
        prompt["messages"][0]["content"][1]["video"].clone()
    }

    fn test_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap().to_be_bytes();
        [size.as_slice(), kind, payload].concat()
    }

    #[test]
    fn qwen4_fragmented_clip_admits_verified_source_frames_only() {
        let mut video = canary_video();
        let source = STANDARD.decode(video["data"].as_str().unwrap()).unwrap();
        assert_eq!(
            validated_inline_mp4_video(&video, 64 * 1024, 16),
            Ok((source.len() as u64, 16))
        );
        assert!(validated_inline_mp4_video(&video, source.len() as u64 - 1, 16).is_err());
        assert!(validated_inline_mp4_video(&video, 64 * 1024, 15).is_err());
        video["num_frames"] = serde_json::json!(1);
        assert!(validated_inline_mp4_video(&video, 64 * 1024, 16).is_err());
        assert!(mp4_video_source_frames(&source[..source.len() - 4], 16).is_err());
        let mut corrupt = source.clone();
        let run = source.windows(4).position(|word| word == b"trun").unwrap();
        corrupt[run + 8..run + 12].copy_from_slice(&1u32.to_be_bytes());
        assert!(mp4_video_source_frames(&corrupt, 16).is_err());
    }

    #[test]
    fn qwen4_mp4_opens_only_video_sample_metadata() {
        let video = canary_video();
        let source = STANDARD.decode(video["data"].as_str().unwrap()).unwrap();
        let mut remaining = MAX_BOXES_PER_VIDEO;
        let boxes = mp4_boxes(&source, &mut remaining).unwrap();
        let mut audio_header = [0; 16];
        let audio_handler = test_box(b"hdlr", &[&[0; 8][..], b"soun"].concat());
        let mut opaque_audio = audio_handler;
        opaque_audio.extend(test_box(b"minf", &u32::MAX.to_be_bytes()));
        opaque_audio.extend(test_box(b"minf", &u32::MAX.to_be_bytes()));
        let add_opaque_audio = |header: &[u8]| {
            let audio = test_box(
                b"trak",
                &[test_box(b"tkhd", header), test_box(b"mdia", &opaque_audio)].concat(),
            );
            let mut input = test_box(b"sidx", &u32::MAX.to_be_bytes());
            input.extend(test_box(b"sidx", &u32::MAX.to_be_bytes()));
            for entry in &boxes {
                if &entry.kind == b"moov" {
                    input.extend(test_box(b"moov", &[entry.payload, &audio].concat()));
                } else {
                    input.extend(test_box(&entry.kind, entry.payload));
                }
            }
            input
        };
        audio_header[12..16].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(
            mp4_video_source_frames(&add_opaque_audio(&audio_header), 16),
            Ok(16)
        );
        audio_header[12..16].copy_from_slice(&1u32.to_be_bytes());
        assert!(mp4_video_source_frames(&add_opaque_audio(&audio_header), 16).is_err());
    }

    #[test]
    fn qwen4_mp4_bounds_active_metadata_and_shared_box_traversal() {
        let video = canary_video();
        let source = STANDARD.decode(video["data"].as_str().unwrap()).unwrap();
        for marker in [b"stsd", b"stts"] {
            let mut corrupt = source.clone();
            let box_type = corrupt.windows(4).position(|word| word == marker).unwrap();
            corrupt[box_type + 8..box_type + 12].copy_from_slice(&u32::MAX.to_be_bytes());
            assert!(mp4_video_source_frames(&corrupt, 16).is_err());
        }
        let mut corrupt = source.clone();
        let stsd = corrupt.windows(4).position(|word| word == b"stsd").unwrap();
        let avc1 = stsd + 16;
        assert_eq!(&corrupt[avc1..avc1 + 4], b"avc1");
        corrupt[avc1 + 28..avc1 + 30].copy_from_slice(&0u16.to_be_bytes());
        assert!(mp4_video_source_frames(&corrupt, 16).is_err());

        let boxes = test_box(b"free", &[]).repeat(3000);
        let mut remaining = MAX_BOXES_PER_VIDEO;
        for _ in 0..5 {
            assert_eq!(mp4_boxes(&boxes, &mut remaining).unwrap().len(), 3000);
        }
        assert!(mp4_boxes(&boxes, &mut remaining).is_err());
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
