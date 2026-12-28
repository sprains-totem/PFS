//! Read-only index of opaque, platform-authorized handles.
pub fn kind(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" | "png" | "heic" | "heif" | "gif" | "webp" | "bmp" | "tif" | "tiff"
        | "dng" | "raw" | "cr2" | "arw" | "avif" | "svg" => "图片",
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" | "wmv" | "flv" => "视频",
        "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "aiff" | "opus" => "音频",
        "pdf" | "md" | "txt" | "doc" | "docx" | "xlsx" | "xls" | "csv" | "ppt" | "pptx" | "rtf"
        | "pages" | "epub" | "numbers" | "key" => "文档",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" => "压缩包",
        _ => "其他",
    }
}

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_GRANTED_ITEMS: usize = 20_000;
pub const MAX_GRANT_ID: usize = 8_192;
pub const MAX_DISPLAY_NAME: usize = 1_024;
pub const MAX_PAGE: usize = 100;
const MAX_INDEX_TEXT_BYTES: usize = 16 * 1024 * 1024;

pub struct GrantedItem {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: Option<u64>,
    pub directory: bool,
}
#[derive(Serialize)]
pub struct Summary {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub mime: String,
    pub size: Option<u64>,
    pub directory: bool,
}

#[derive(Default)]
pub struct GrantedIndex {
    items: BTreeMap<(bool, String, String), Summary>,
    ids: BTreeSet<String>,
    text_bytes: usize,
}

#[derive(Serialize)]
pub struct Page<'a> {
    pub items: Vec<&'a Summary>,
    pub next: Option<usize>,
}
impl GrantedIndex {
    /// Insertion is idempotent within an observation, using provider IDs only.
    /// The host must discard the entire observation if its authorization changes.
    pub fn insert(&mut self, item: GrantedItem) -> anyhow::Result<()> {
        anyhow::ensure!(
            !item.id.is_empty()
                && item.id.len() <= MAX_GRANT_ID
                && !item.name.is_empty()
                && item.name.len() <= MAX_DISPLAY_NAME
                && item.mime.len() <= 128,
            "INVALID_GRANTED_ITEM"
        );
        if self.ids.contains(&item.id) {
            return Ok(());
        }
        anyhow::ensure!(
            self.items.len() < MAX_GRANTED_ITEMS,
            "GRANT_SCOPE_TOO_LARGE"
        );
        let text_bytes = 3 * item.id.len() + 2 * item.name.len() + item.mime.len();
        anyhow::ensure!(
            self.text_bytes + text_bytes <= MAX_INDEX_TEXT_BYTES,
            "GRANT_SCOPE_TOO_LARGE"
        );
        let ext = item.name.rsplit_once('.').map_or("", |(_, e)| e);
        let file_kind = match (item.directory, item.mime.split_once('/').map(|p| p.0)) {
            (true, _) => "文件夹",
            (false, Some("image")) => "图片",
            (false, Some("video")) => "视频",
            (false, Some("audio")) => "音频",
            _ => kind(&ext.to_ascii_lowercase()),
        };
        let key = (
            !item.directory,
            item.name.to_ascii_lowercase(),
            item.id.clone(),
        );
        self.ids.insert(item.id.clone());
        self.text_bytes += text_bytes;
        self.items.insert(
            key,
            Summary {
                id: item.id,
                name: item.name,
                mime: item.mime,
                size: item.size,
                directory: item.directory,
                kind: file_kind,
            },
        );
        Ok(())
    }

    /// An offset belongs to one sealed observation and one filter.
    pub fn page(
        &self,
        text: &str,
        filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> anyhow::Result<Page<'_>> {
        anyhow::ensure!(
            text.len() <= MAX_DISPLAY_NAME
                && (1..=MAX_PAGE).contains(&limit)
                && offset <= self.items.len(),
            "INVALID_PAGE"
        );
        let text = text.to_ascii_lowercase();
        let mut rows = self
            .items
            .iter()
            .filter(|((_, searchable, _), item)| {
                searchable.contains(&text) && filter.is_none_or(|f| f == item.kind)
            })
            .skip(offset)
            .take(limit + 1)
            .map(|(_, item)| item)
            .collect::<Vec<_>>();
        let next = if rows.len() > limit {
            rows.pop();
            Some(offset + limit)
        } else {
            None
        };
        Ok(Page { items: rows, next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_stay_opaque_and_page_by_stable_order() -> anyhow::Result<()> {
        let mut index = GrantedIndex::default();
        for (id, name, mime, directory) in [
            (
                "content://x/tree/1%3A/a",
                "杭州.JPG",
                "application/octet-stream",
                false,
            ),
            ("content://x/item/4", "杭州.JPG", "image/jpeg", false),
            ("content://x/item/4", "omitted duplicate", "", false),
            ("content://x/tree/2%3A/a", "收集", "", true),
        ] {
            index.insert(GrantedItem {
                id: id.into(),
                name: name.into(),
                mime: mime.into(),
                directory,
                size: None,
            })?;
        }
        let p = index.page("", None, 0, 1)?;
        assert!(p.items[0].directory);
        let p = index.page("杭州.jpg", Some("图片"), 0, 1)?;
        assert_eq!(p.next, Some(1));
        let p2 = index.page("杭州.jpg", Some("图片"), p.next.unwrap(), 1)?;
        assert_ne!(p.items[0].id, p2.items[0].id);
        assert!(p2.next.is_none());
        assert!(index.page("", None, 0, 0).is_err());
        Ok(())
    }

    #[test]
    fn limits_long_provider_metadata_before_unbounded_allocation() -> anyhow::Result<()> {
        let mut index = GrantedIndex::default();
        let repeat = "u".repeat(MAX_GRANT_ID - 4);
        for i in 0..MAX_GRANTED_ITEMS {
            let result = index.insert(GrantedItem {
                id: format!("{repeat}{i:04x}"),
                name: "test.txt".into(),
                mime: "".into(),
                size: None,
                directory: false,
            });
            if let Err(error) = result {
                assert_eq!(error.to_string(), "GRANT_SCOPE_TOO_LARGE");
                assert_eq!(index.items.len(), i);
                assert!(index.text_bytes <= MAX_INDEX_TEXT_BYTES);
                assert!(i > 0 && i < MAX_GRANTED_ITEMS);
                return Ok(());
            }
        }
        anyhow::bail!("index accepted more than the text budget")
    }
}
