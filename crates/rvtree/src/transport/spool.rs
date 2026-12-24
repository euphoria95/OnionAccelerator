//! A local spool standing in for random access the server will not give.
//!
//! When a server refuses ranges, the only thing it will do is stream the entity from
//! byte zero, once, and the metadata of every format worth listing sits at the far end
//! of that stream. So this takes the one stream on offer, writes it to disk, and hands
//! back a [`Blob`] — after which every walker reads a local file at local speed.
//!
//! **There is no resume**, which is why `--spool PATH` exists: name the file and a
//! second attempt costs nothing if the first one finished. And **short is not an error
//! the server reports**, so the byte count is checked against Content-Length here.

use super::rangefile::Blob;
use super::{Headers, Transport};
use crate::budget::Budget;
use crate::error::{Error, Result};
use crate::util::hb;
use log::{debug, info, warn};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const WRITE_CHUNK: usize = 256 * 1024;

/// Stream `url` to disk in one pass and open the result for random access.
///
/// `path` names a file to keep and to reuse: an existing one of exactly the expected
/// size is taken as the archive and nothing is transferred. Without it the spool goes to
/// a temporary file that is deleted when the returned blob is dropped.
pub fn spool(
    transport: &Transport,
    url: &str,
    path: Option<&Path>,
    expected_size: Option<u64>,
    headers: Option<Headers>,
    budget: Arc<Budget>,
    on_progress: &mut dyn FnMut(u64),
) -> Result<Arc<Blob>> {
    let keep = path.is_some();
    if let (Some(path), Some(expected)) = (path, expected_size) {
        if std::fs::metadata(path).map(|m| m.len()).ok() == Some(expected) {
            info!(
                "reusing the spool already at {} ({})",
                path.display(),
                hb(expected)
            );
            let file = File::open(path)?;
            return Ok(Blob::spool(
                file,
                path.to_path_buf(),
                true,
                url,
                expected,
                headers.unwrap_or_default(),
                budget,
            ));
        }
    }

    let mut stream = transport.open_stream(url)?;
    if let Some(expected) = expected_size {
        if stream.size != expected {
            // On a gated host the probe and the transfer are two separate grants, and a
            // size that moved between them means the thing behind the URL moved too.
            warn!(
                "size changed between probe and transfer: {} then {}",
                hb(expected),
                hb(stream.size)
            );
        }
    }
    let (target, mut fh) = open_target(path)?;
    let copied = {
        let mut writer = std::io::BufWriter::with_capacity(WRITE_CHUNK, &mut fh);
        let r = stream.copy_to(&mut writer, WRITE_CHUNK, on_progress);
        let flushed = writer.flush();
        r.and_then(|n| flushed.map(|()| n).map_err(Error::Io))
    };
    drop(fh);
    let written = match copied {
        Ok(n) => n,
        Err(e) => {
            discard(&target, keep);
            return Err(e);
        }
    };
    if written != stream.size {
        discard(&target, keep);
        return Err(Error::Spool(format!(
            "transfer ended after {} of {}. This server serves no partial content, so there is \
             nothing to resume from — the whole file has to come again.",
            hb(written),
            hb(stream.size)
        )));
    }
    info!("spooled {} to {}", hb(written), target.display());
    let headers = headers.unwrap_or_else(|| stream.headers.clone());
    let file = File::open(&target)?;
    Ok(Blob::spool(
        file, target, keep, url, written, headers, budget,
    ))
}

fn open_target(path: Option<&Path>) -> Result<(PathBuf, File)> {
    if let Some(path) = path {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        return Ok((path.to_path_buf(), file));
    }
    let tmp = tempfile::Builder::new()
        .prefix("rvtree-")
        .suffix(".spool")
        .tempfile()?;
    let (file, path) = tmp.keep().map_err(|e| Error::Io(e.error))?;
    Ok((path, file))
}

/// Remove a spool that came up short, so it is never mistaken for a complete one.
fn discard(path: &Path, keep: bool) {
    if keep {
        // Named by the user, and a partial file under that name would be taken for the
        // archive by the next run; only the empty-handed case is safe to leave around.
        if let Ok(f) = OpenOptions::new().write(true).open(path) {
            let _ = f.set_len(0);
        }
        return;
    }
    if std::fs::remove_file(path).is_err() {
        debug!("could not remove {}", path.display());
    }
}
