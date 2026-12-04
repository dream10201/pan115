use serde::Deserialize;

/// A file or folder. Deserializes from both the listing (`fid`, `fn`, …) and
/// the search (`file_id`, `file_name`, …) response shapes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Entry {
    #[serde(rename = "fid", alias = "file_id", deserialize_with = "de::string")]
    pub id: String,
    #[serde(rename = "pid", alias = "parent_id", deserialize_with = "de::string")]
    pub parent_id: String,
    #[serde(rename = "fn", alias = "file_name")]
    pub name: String,
    #[serde(rename = "fc", alias = "file_category", deserialize_with = "de::is_folder")]
    pub is_dir: bool,
    #[serde(rename = "fs", alias = "file_size", deserialize_with = "de::u64")]
    pub size: u64,
    #[serde(rename = "pc", alias = "pick_code")]
    pub pick_code: String,
    pub sha1: String,
    #[serde(rename = "upt", alias = "user_utime", deserialize_with = "de::i64")]
    pub modified: i64,
    #[serde(rename = "ism", deserialize_with = "de::flag")]
    pub starred: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Listing {
    #[serde(rename = "data")]
    pub entries: Vec<Entry>,
    #[serde(deserialize_with = "de::u64")]
    pub count: u64,
    pub path: Vec<Crumb>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Crumb {
    #[serde(rename = "cid", deserialize_with = "de::string")]
    pub id: String,
    pub name: String,
}

impl Crumb {
    pub fn root() -> Self {
        Self {
            id: "0".into(),
            name: "全部文件".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct User {
    #[serde(deserialize_with = "de::string")]
    pub user_id: String,
    pub user_name: String,
    #[serde(rename = "rt_space_info")]
    pub space: Space,
    #[serde(rename = "vip_info")]
    pub vip: Vip,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Space {
    pub all_total: Bytes,
    pub all_use: Bytes,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Bytes {
    #[serde(deserialize_with = "de::u64")]
    pub size: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Vip {
    pub level_name: String,
    #[serde(deserialize_with = "de::i64")]
    pub expire: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Trashed {
    #[serde(deserialize_with = "de::string")]
    pub id: String,
    pub file_name: String,
    #[serde(rename = "type", deserialize_with = "de::string")]
    pub kind: String,
    #[serde(deserialize_with = "de::u64")]
    pub file_size: u64,
    #[serde(deserialize_with = "de::i64")]
    pub dtime: i64,
    pub parent_name: String,
}

impl Trashed {
    pub fn is_dir(&self) -> bool {
        self.kind == "2"
    }
}

#[derive(Debug, Clone, Default)]
pub struct TrashPage {
    pub items: Vec<Trashed>,
    pub count: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OfflineTask {
    pub info_hash: String,
    pub name: String,
    #[serde(deserialize_with = "de::u64")]
    pub size: u64,
    #[serde(rename = "percentDone", deserialize_with = "de::f64")]
    pub percent: f64,
    #[serde(deserialize_with = "de::i64")]
    pub status: i64,
    #[serde(deserialize_with = "de::i64")]
    pub add_time: i64,
    #[serde(deserialize_with = "de::string")]
    pub file_id: String,
    #[serde(deserialize_with = "de::string")]
    pub wp_path_id: String,
    pub url: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OfflinePage {
    #[serde(deserialize_with = "de::u64")]
    pub page: u64,
    #[serde(deserialize_with = "de::u64")]
    pub page_count: u64,
    #[serde(deserialize_with = "de::u64")]
    pub count: u64,
    pub tasks: Vec<OfflineTask>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Quota {
    #[serde(deserialize_with = "de::u64")]
    pub count: u64,
    #[serde(deserialize_with = "de::u64")]
    pub used: u64,
    #[serde(deserialize_with = "de::u64")]
    pub surplus: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AddResult {
    #[serde(deserialize_with = "de::flag")]
    pub state: bool,
    pub message: String,
    pub url: String,
}

/// Lenient field decoders: the API mixes strings, numbers and `null` for the same field.
pub(crate) mod de {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    pub fn to_i64(value: &Value) -> i64 {
        match value {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
            Value::String(s) => s.trim().parse::<f64>().map_or(0, |f| f as i64),
            Value::Bool(b) => i64::from(*b),
            _ => 0,
        }
    }

    pub fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(match Value::deserialize(d)? {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => other.to_string(),
        })
    }

    pub fn i64<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        Ok(to_i64(&Value::deserialize(d)?))
    }

    pub fn u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        Ok(to_i64(&Value::deserialize(d)?).max(0) as u64)
    }

    pub fn f64<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        Ok(match Value::deserialize(d)? {
            Value::Number(n) => n.as_f64().unwrap_or(0.0),
            Value::String(s) => s.trim().parse().unwrap_or(0.0),
            _ => 0.0,
        })
    }

    pub fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        Ok(to_i64(&Value::deserialize(d)?) == 1)
    }

    /// `fc` / `file_category`: `"0"` marks a folder.
    pub fn is_folder<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        let value = Value::deserialize(d)?;
        Ok(!value.is_null() && to_i64(&value) == 0)
    }
}
