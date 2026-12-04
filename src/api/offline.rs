use super::{AddResult, Client, OfflinePage, Quota, Result, decode, params};

/// `flag` values accepted by the clear-tasks endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clear {
    Completed = 0,
    Failed = 2,
}

impl Client {
    pub async fn offline_tasks(&self, page: u64) -> Result<OfflinePage> {
        decode(&self.get("/offline/get_task_list", params! { "page" => page }).await?["data"])
    }

    pub async fn offline_quota(&self) -> Result<Quota> {
        decode(&self.get("/offline/get_quota_info", vec![]).await?["data"])
    }

    pub async fn offline_add(&self, urls: &str, folder: &str) -> Result<Vec<AddResult>> {
        let params = params! { "urls" => urls, "wp_path_id" => folder };
        decode::<Option<_>>(&self.post("/offline/add_task_urls", params).await?["data"])
            .map(Option::unwrap_or_default)
    }

    pub async fn offline_delete(&self, info_hash: &str) -> Result<()> {
        self.post("/offline/del_task", params! { "info_hash" => info_hash })
            .await
            .map(drop)
    }

    pub async fn offline_clear(&self, which: Clear) -> Result<()> {
        self.post("/offline/clear_task", params! { "flag" => which as u8 })
            .await
            .map(drop)
    }
}
