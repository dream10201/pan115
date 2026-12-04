use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use super::{Client, Entry, Error, Listing, Result, TrashPage, Trashed, User, decode, params};

pub const PAGE: u64 = 200;
const MAX_PAGE: u64 = 1150;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortField {
    Name,
    Size,
    #[default]
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sort {
    pub field: SortField,
    pub asc: bool,
}

impl Sort {
    fn key(self) -> &'static str {
        match self.field {
            SortField::Name => "file_name",
            SortField::Size => "file_size",
            SortField::Modified => "user_utime",
        }
    }
}

impl Client {
    pub async fn user(&self) -> Result<User> {
        decode(&self.get("/user/info", vec![]).await?["data"])
    }

    pub async fn list(&self, cid: &str, offset: u64, limit: u64, sort: Sort) -> Result<Listing> {
        let params = params! {
            "cid" => cid,
            "offset" => offset,
            "limit" => limit,
            "show_dir" => 1,
            "custom_order" => 1,
            "o" => sort.key(),
            "asc" => u8::from(sort.asc),
        };
        decode(&self.get("/ufile/files", params).await?)
    }

    pub async fn search(&self, keyword: &str, offset: u64) -> Result<Listing> {
        let params = params! {
            "search_value" => keyword,
            "offset" => offset,
            "limit" => PAGE,
        };
        decode(&self.get("/ufile/search", params).await?)
    }

    pub async fn mkdir(&self, parent: &str, name: &str) -> Result<()> {
        self.post("/folder/add", params! { "pid" => parent, "file_name" => name })
            .await
            .map(drop)
    }

    pub async fn rename(&self, id: &str, name: &str) -> Result<()> {
        self.post("/ufile/update", params! { "file_id" => id, "file_name" => name })
            .await
            .map(drop)
    }

    pub async fn star(&self, id: &str, starred: bool) -> Result<()> {
        self.post("/ufile/update", params! { "file_id" => id, "star" => u8::from(starred) })
            .await
            .map(drop)
    }

    pub async fn move_to(&self, ids: &[String], target: &str) -> Result<()> {
        self.post("/ufile/move", params! { "file_ids" => ids.join(","), "to_cid" => target })
            .await
            .map(drop)
    }

    pub async fn copy_to(&self, ids: &[String], target: &str) -> Result<()> {
        self.post("/ufile/copy", params! { "file_id" => ids.join(","), "pid" => target })
            .await
            .map(drop)
    }

    pub async fn delete(&self, ids: &[String], parent: &str) -> Result<()> {
        self.post("/ufile/delete", params! { "file_ids" => ids.join(","), "parent_id" => parent })
            .await
            .map(drop)
    }

    pub async fn download_url(&self, pick_code: &str) -> Result<String> {
        let body = self.post("/ufile/downurl", params! { "pick_code" => pick_code }).await?;
        body["data"]
            .as_object()
            .into_iter()
            .flat_map(|files| files.values())
            .find_map(|file| file["url"]["url"].as_str())
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| Error::Local("无法获取下载地址".into()))
    }

    /// Lists every file below `folder`, paired with its path relative to `folder`'s parent.
    pub async fn walk(&self, folder: &Entry) -> Result<Vec<(PathBuf, Entry)>> {
        let mut files = Vec::new();
        let mut pending = vec![(PathBuf::from(&folder.name), folder.id.clone())];
        while let Some((dir, cid)) = pending.pop() {
            let mut offset = 0;
            loop {
                let page = self.list(&cid, offset, MAX_PAGE, Sort::default()).await?;
                let fetched = page.entries.len() as u64;
                for entry in page.entries {
                    let path = dir.join(&entry.name);
                    if entry.is_dir {
                        pending.push((path, entry.id));
                    } else {
                        files.push((path, entry));
                    }
                }
                offset += fetched;
                if fetched == 0 || offset >= page.count {
                    break;
                }
            }
        }
        Ok(files)
    }

    pub async fn trash(&self, offset: u64) -> Result<TrashPage> {
        let body = self.get("/rb/list", params! { "offset" => offset, "limit" => PAGE }).await?;
        let data = &body["data"];
        let mut items: Vec<Trashed> = data
            .as_object()
            .into_iter()
            .flat_map(|data| data.values())
            .filter(|value| value.is_object())
            .filter_map(|value| Trashed::deserialize(value).ok())
            .collect();
        items.sort_by_key(|item| std::cmp::Reverse(item.dtime));
        Ok(TrashPage {
            items,
            count: super::model::de::to_i64(&data["count"]).max(0) as u64,
        })
    }

    pub async fn restore(&self, ids: &[String]) -> Result<()> {
        self.post("/rb/revert", params! { "tid" => ids.join(",") }).await.map(drop)
    }

    /// Permanently deletes `ids`, or empties the whole recycle bin when `ids` is empty.
    pub async fn purge(&self, ids: &[String]) -> Result<()> {
        let params = if ids.is_empty() { vec![] } else { params! { "tid" => ids.join(",") } };
        self.post("/rb/del", params).await.map(drop::<Value>)
    }
}
