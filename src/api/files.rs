use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::model::de;
use super::{Client, Entry, Error, Listing, Result, TrashPage, Trashed, User, decode, params};

pub const PAGE: u64 = 200;
pub const MAX_PAGE: u64 = 1150;
const LISTING_TTL: Duration = Duration::from_secs(120);
const URL_TTL: Duration = Duration::from_secs(600);
const URL_BATCH: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortField {
    Name,
    Size,
    #[default]
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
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

type ListingKey = (String, u64, Sort);

/// Responses kept in memory between requests.
#[derive(Default)]
pub(super) struct Cache {
    revision: AtomicU64,
    listings: Mutex<HashMap<ListingKey, (Instant, Listing)>>,
    urls: Mutex<Urls>,
    resolving: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Urls {
    /// Pick codes of queued downloads, in the order they are expected to start.
    wanted: Vec<String>,
    resolved: HashMap<String, (Instant, String)>,
}

fn download_urls(body: &serde_json::Value, pick_codes: &[String]) -> HashMap<String, String> {
    body["data"]
        .as_object()
        .into_iter()
        .flat_map(|files| files.values())
        .filter_map(|file| {
            let code = file["pick_code"].as_str().filter(|code| !code.is_empty());
            let url = file["url"]["url"].as_str().filter(|url| !url.is_empty());
            let code = code.or((pick_codes.len() == 1).then(|| pick_codes[0].as_str()))?;
            Some((code.to_owned(), url?.to_owned()))
        })
        .collect()
}

impl Client {
    /// Increases whenever this client changes the drive's contents.
    pub fn revision(&self) -> u64 {
        self.session.cache.revision.load(Ordering::SeqCst)
    }

    /// Marks the drive as changed, dropping every cached listing.
    pub fn touch(&self) {
        let cache = &self.session.cache;
        cache.revision.fetch_add(1, Ordering::SeqCst);
        cache.listings.lock().unwrap().clear();
    }

    /// The first `limit` entries of `cid`, reused for a short while unless `fresh` is set
    /// or the drive changed in the meantime.
    pub async fn list_cached(&self, cid: &str, limit: u64, sort: Sort, fresh: bool) -> Result<Listing> {
        let cache = &self.session.cache;
        let key = (cid.to_owned(), limit, sort);
        if !fresh
            && let Some((at, listing)) = cache.listings.lock().unwrap().get(&key)
            && at.elapsed() < LISTING_TTL
        {
            return Ok(listing.clone());
        }
        let revision = self.revision();
        let listing = self.list(cid, 0, limit, sort).await?;
        let mut listings = cache.listings.lock().unwrap();
        if self.revision() == revision {
            listings.retain(|_, (at, _)| at.elapsed() < LISTING_TTL);
            listings.insert(key, (Instant::now(), listing.clone()));
        }
        Ok(listing)
    }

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

    /// Creates folder `name` in `parent`, returning its id.
    pub async fn mkdir(&self, parent: &str, name: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Created {
            #[serde(deserialize_with = "de::string")]
            file_id: String,
        }
        let body = self.post("/folder/add", params! { "pid" => parent, "file_name" => name }).await;
        self.touch();
        let created: Created = decode(&body?["data"])?;
        if created.file_id.is_empty() {
            return Err(Error::Decode("缺少 file_id".into()));
        }
        Ok(created.file_id)
    }

    pub async fn rename(&self, id: &str, name: &str) -> Result<()> {
        self.change("/ufile/update", params! { "file_id" => id, "file_name" => name }).await
    }

    pub async fn star(&self, id: &str, starred: bool) -> Result<()> {
        self.change("/ufile/update", params! { "file_id" => id, "star" => u8::from(starred) }).await
    }

    pub async fn move_to(&self, ids: &[String], target: &str) -> Result<()> {
        self.change("/ufile/move", params! { "file_ids" => ids.join(","), "to_cid" => target }).await
    }

    pub async fn copy_to(&self, ids: &[String], target: &str) -> Result<()> {
        self.change("/ufile/copy", params! { "file_id" => ids.join(","), "pid" => target }).await
    }

    pub async fn delete(&self, ids: &[String], parent: &str) -> Result<()> {
        self.change("/ufile/delete", params! { "file_ids" => ids.join(","), "parent_id" => parent }).await
    }

    /// Announces downloads about to be queued so their addresses can be fetched together.
    pub fn expect_downloads(&self, pick_codes: impl IntoIterator<Item = String>) {
        self.session.cache.urls.lock().unwrap().wanted.extend(pick_codes);
    }

    /// Resolves `pick_code`, fetching it along with the next expected downloads.
    pub async fn download_url(&self, pick_code: &str) -> Result<String> {
        let cache = &self.session.cache;
        let _resolving = cache.resolving.lock().await;
        let batch = {
            let mut urls = cache.urls.lock().unwrap();
            urls.wanted.retain(|code| code != pick_code);
            urls.resolved.retain(|_, (at, _)| at.elapsed() < URL_TTL);
            if let Some((_, url)) = urls.resolved.remove(pick_code) {
                return Ok(url);
            }
            let take = urls.wanted.len().min(URL_BATCH - 1);
            std::iter::once(pick_code.to_owned()).chain(urls.wanted.drain(..take)).collect::<Vec<_>>()
        };
        let resolved = match self.download_urls(&batch).await {
            Err(_) if batch.len() > 1 => self.download_urls(&batch[..1]).await?,
            result => result?,
        };
        let now = Instant::now();
        let mut urls = cache.urls.lock().unwrap();
        let mut found = None;
        for (code, url) in resolved {
            if code == pick_code {
                found = Some(url);
            } else {
                urls.resolved.insert(code, (now, url));
            }
        }
        found.ok_or_else(|| Error::Local("无法获取下载地址".into()))
    }

    /// Download addresses keyed by pick code.
    async fn download_urls(&self, pick_codes: &[String]) -> Result<HashMap<String, String>> {
        let body = self.post("/ufile/downurl", params! { "pick_code" => pick_codes.join(",") }).await?;
        Ok(download_urls(&body, pick_codes))
    }

    /// Lists every file below `folder`, paired with its path relative to `folder`'s parent.
    pub async fn walk(&self, folder: &Entry) -> Result<Vec<(PathBuf, Entry)>> {
        let mut files = Vec::new();
        let mut pending = vec![(PathBuf::from(&folder.name), folder.id.clone())];
        while let Some((dir, cid)) = pending.pop() {
            for entry in self.list_all(&cid).await? {
                let path = dir.join(&entry.name);
                if entry.is_dir {
                    pending.push((path, entry.id));
                } else {
                    files.push((path, entry));
                }
            }
        }
        Ok(files)
    }

    /// Ids of the folders directly inside `parent`, by name.
    pub async fn subfolders(&self, parent: &str) -> Result<HashMap<String, String>> {
        let entries = self.list_all(parent).await?;
        Ok(entries.into_iter().filter(|entry| entry.is_dir).map(|entry| (entry.name, entry.id)).collect())
    }

    /// Every entry directly inside `cid`.
    async fn list_all(&self, cid: &str) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        loop {
            let page = self.list(cid, entries.len() as u64, MAX_PAGE, Sort::default()).await?;
            let fetched = page.entries.len();
            entries.extend(page.entries);
            if fetched == 0 || entries.len() as u64 >= page.count {
                return Ok(entries);
            }
        }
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
        self.change("/rb/revert", params! { "tid" => ids.join(",") }).await
    }

    /// Permanently deletes `ids`, or empties the whole recycle bin when `ids` is empty.
    pub async fn purge(&self, ids: &[String]) -> Result<()> {
        let params = if ids.is_empty() { vec![] } else { params! { "tid" => ids.join(",") } };
        self.change("/rb/del", params).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn maps_download_urls_by_pick_code() {
        let body = json!({ "data": {
            "1": { "pick_code": "a", "url": { "url": "https://a" } },
            "2": { "pick_code": "b", "url": { "url": "" } },
            "3": { "pick_code": "c", "url": { "url": "https://c" } },
        }});
        let codes = ["a", "b", "c"].map(String::from);
        let urls = super::download_urls(&body, &codes);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls["a"], "https://a");
        assert_eq!(urls["c"], "https://c");
    }

    #[test]
    fn single_download_url_needs_no_pick_code() {
        let body = json!({ "data": { "1": { "url": { "url": "https://a" } } } });
        let urls = super::download_urls(&body, &["a".to_owned()]);
        assert_eq!(urls["a"], "https://a");
    }
}
