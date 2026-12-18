//! Inspect only the retained unfinished index. A crashed snapshot may need
//! redb repair. Permit repair only in a private, disposable copy, never in the
//! original provider file. This code runs only during operator recovery.
use super::*;
use std::collections::BTreeSet;

const MAX_COPY: u64 = 512 * 1024 * 1024;

fn snapshot(path: &Path) -> Result<std::fs::File> {
    let source = existing_private_file(path)?;
    let mut copy = storage(tempfile::tempfile_in(path.parent().ok_or(Error::File)?))?;
    #[cfg(unix)]
    {
        use rustix::fs::{flock, FlockOperation};
        use std::io::Read;
        storage(flock(&source, FlockOperation::NonBlockingLockShared))?;
        let size = storage(source.metadata())?.len();
        require((1..=MAX_COPY).contains(&size))?;
        require(storage(std::io::copy(&mut source.take(MAX_COPY + 1), &mut copy))? == size)?;
    }
    #[cfg(windows)]
    {
        use std::io::Write;
        let size = storage(source.len())?;
        require((1..=MAX_COPY).contains(&size))?;
        let mut bytes = zeroize::Zeroizing::new(vec![0; 64 * 1024]);
        let mut offset = 0;
        while offset < size {
            let count = (size - offset).min(bytes.len() as u64) as usize;
            storage(source.read(offset, &mut bytes[..count]))?;
            storage(copy.write_all(&bytes[..count]))?;
            offset += count as u64;
        }
    }
    #[cfg(not(any(unix, windows)))]
    return Err(Error::UnsupportedFileProtection);
    Ok(copy)
}

pub(crate) fn unfinished(
    path: &Path,
    identity: &Identity,
    market: &str,
    limit: usize,
) -> Result<(u64, BTreeSet<Digest>)> {
    let mut builder = Database::builder();
    builder.set_cache_size(8 * 1024 * 1024);
    let db = storage(builder.create_file(snapshot(path)?))?;
    let tx = storage(db.begin_read())?;
    let meta: Meta = decode(
        storage(storage(tx.open_table(META))?.get("state"))?
            .ok_or(Error::Invalid)?
            .value(),
    )?;
    let unfinished = storage(tx.open_table(UNFINISHED))?;
    let records = storage(tx.open_table(RECORDS))?;
    require(
        meta.identity == *identity
            && meta.schema == 9
            && meta.unfinished == storage(unfinished.len())?
            && meta.unfinished <= limit as u64
            && meta.records == storage(records.len())?
            && meta.records.checked_sub(meta.unfinished)
                == Some(storage(storage(tx.open_table(EXPIRY))?.len())?),
    )?;
    let mut terms = BTreeSet::new();
    for row in storage(unfinished.iter())? {
        let (key, attempt) = storage(row)?;
        let r = read_record(&records, &Digest::new(key.value())?, attempt.value())?;
        require(
            r.phase != Phase::Closed
                && r.binding.provider_pubkey == identity.controller_pubkey
                && r.binding.market_id.as_str() == market
                && terms.insert(r.binding.accepted_terms),
        )?;
    }
    Ok((meta.generation, terms))
}
