//! `DocToText` and `XlsToText`: Word's and Excel's old formats, read by
//! antiword and xls2csv where they are installed.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::safe_exec::{self, Limits};

const LIMITS: Limits = Limits {
    timeout: Duration::from_secs(5),
    cpu_seconds: 5,
    memory_bytes: 256 * 1024 * 1024,
    file_size_bytes: 1024 * 1024,
    open_files: 64,
    max_output_bytes: 4 * super::MAX_EXTRACTED_TEXT_CHARS as u64,
};

/// The file for the command to read, gone with this.
struct TempFile(PathBuf);

impl TempFile {
    async fn write(bytes: &[u8]) -> io::Result<TempFile> {
        use tokio::io::AsyncWriteExt;
        let name = format!("discourse-document-{:032x}", rand::random::<u128>());
        let path = std::env::temp_dir().join(name);
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await?;
        let temp = TempFile(path);
        file.write_all(bytes).await?;
        file.flush().await?;
        Ok(temp)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            tracing::warn!(path = %self.0.display(), "could not remove a temporary file: {e}");
        }
    }
}

/// None where the command is not installed.
pub async fn doc(bytes: &[u8]) -> io::Result<Option<Vec<u8>>> {
    convert(bytes, "antiword", &["-w", "0"], "doc").await
}

pub async fn xls(bytes: &[u8]) -> io::Result<Option<Vec<u8>>> {
    convert(bytes, "xls2csv", &[], "xls").await
}

async fn convert(
    bytes: &[u8],
    program: &str,
    args: &[&str],
    extension: &str,
) -> io::Result<Option<Vec<u8>>> {
    let Some(program) = safe_exec::which(program) else {
        return Ok(None);
    };
    let file = TempFile::write(bytes).await?;
    let path = file.0.canonicalize()?;
    let mut args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    args.push(path.as_os_str());
    let read = [Path::new("/etc/catdocrc").to_path_buf(), path.clone()];
    safe_exec::capture(
        &program,
        &args,
        &read,
        &LIMITS,
        &format!("Failed to convert .{extension} upload to text"),
    )
    .await
    .map(Some)
}
