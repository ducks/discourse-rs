//! `DocumentExtractors::ZipReader`: the parts of an office document, with
//! limits on what they may unpack to.

use std::io::{Cursor, Read};

use super::ConvertError;

/// Each format's `MAX_ENTRY_XML_BYTES`, `MAX_TOTAL_XML_BYTES` and
/// `MAX_ZIP_ENTRIES`, which all have the same.
const MAX_ENTRY_BYTES: u64 = 10 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 30 * 1024 * 1024;
const MAX_ENTRIES: usize = 1_000;

pub struct ZipReader<'a> {
    archive: zip::ZipArchive<Cursor<&'a [u8]>>,
    /// The archive's entries in its directory's order.
    names: Vec<String>,
    total: u64,
}

impl<'a> ZipReader<'a> {
    pub fn open(bytes: &'a [u8]) -> Result<ZipReader<'a>, ConvertError> {
        let archive = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| ConvertError(format!("Zip::Error: {e}")))?;
        if archive.len() > MAX_ENTRIES {
            return Err(ConvertError(format!(
                "Zip archive has too many entries (limit: {MAX_ENTRIES})"
            )));
        }
        let names = (0..archive.len())
            .filter_map(|i| archive.name_for_index(i).map(str::to_string))
            .collect();
        Ok(ZipReader {
            archive,
            names,
            total: 0,
        })
    }

    /// The names of the entries that are files.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.names
            .iter()
            .map(String::as_str)
            .filter(|n| !n.ends_with('/'))
    }

    /// The text of the entry of that name, or of that name in the folder
    /// the whole archive is in; None when there is none.
    pub fn find(&mut self, name: &str) -> Result<Option<String>, ConvertError> {
        if self.names.iter().any(|n| n == name) {
            return self.read(name).map(Some);
        }
        let Some(prefixed) = self.root_prefix().map(|p| format!("{p}{name}")) else {
            return Ok(None);
        };
        if self.names.contains(&prefixed) {
            return self.read(&prefixed).map(Some);
        }
        Ok(None)
    }

    pub fn read(&mut self, name: &str) -> Result<String, ConvertError> {
        let too_large = || {
            ConvertError(format!(
                "Zip entry {name:?} exceeds {MAX_ENTRY_BYTES} bytes"
            ))
        };
        let entry = self
            .archive
            .by_name(name)
            .map_err(|e| ConvertError(format!("Zip::Error: {e}")))?;
        if entry.size() > MAX_ENTRY_BYTES {
            return Err(too_large());
        }
        let mut out = Vec::new();
        entry
            .take(MAX_ENTRY_BYTES + 1)
            .read_to_end(&mut out)
            .map_err(|e| ConvertError(format!("Zip::Error: {e}")))?;
        if out.len() as u64 > MAX_ENTRY_BYTES {
            return Err(too_large());
        }
        self.total += out.len() as u64;
        if self.total > MAX_TOTAL_BYTES {
            return Err(ConvertError(format!(
                "Zip archive decompressed size exceeds {MAX_TOTAL_BYTES} bytes"
            )));
        }
        Ok(super::text::force_utf8(&out))
    }

    fn root_prefix(&self) -> Option<String> {
        let names: Vec<&String> = self
            .names
            .iter()
            .filter(|n| {
                let base = n.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                !n.starts_with("__MACOSX/") && !base.starts_with('.')
            })
            .collect();
        let (first, _) = names.first()?.split_once('/')?;
        let prefix = format!("{first}/");
        names
            .iter()
            .all(|n| n.starts_with(&prefix))
            .then_some(prefix)
    }
}
