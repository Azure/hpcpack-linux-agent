//! `nodemanager.json`. It holds the cluster authentication key, so every write is atomic and mode 0600.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use parking_lot::RwLock;
use serde_json::{Map, Value};

/// Copies left behind by earlier agents or by the previously documented key rotation steps.
const LEFTOVERS: [&str; 3] = ["nodemanager.json.tmp", "nodemanager_backup.json", "nodemanager_updated.json"];

pub struct Config {
    path: PathBuf,
    data: RwLock<Map<String, Value>>,
}

impl Config {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        restrict(&path).with_context(|| format!("cannot restrict permissions of {}", path.display()))?;
        for name in LEFTOVERS {
            let _ = restrict(&path.with_file_name(name));
        }
        let text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let data = serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
        Ok(Self { path, data: RwLock::new(data) })
    }

    pub fn str(&self, name: &str) -> String {
        self.data.read().get(name).and_then(Value::as_str).unwrap_or_default().to_owned()
    }

    pub fn int(&self, name: &str) -> Option<i64> {
        self.data.read().get(name).and_then(Value::as_i64)
    }

    pub fn bool(&self, name: &str) -> bool {
        self.data.read().get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn list(&self, name: &str) -> Vec<String> {
        let data = self.data.read();
        let items = data.get(name).and_then(Value::as_array);
        items.into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect()
    }

    pub fn set(&self, name: &str, value: &str) -> Result<()> {
        let mut data = self.data.write();
        data.insert(name.to_owned(), value.into());
        write_private(&self.path, &serde_json::to_vec(&*data)?)
            .with_context(|| format!("cannot save {}", self.path.display()))
    }
}

fn restrict(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_file() && meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Replaces `path` atomically. The temporary file is never readable by anyone but its owner.
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("json.new");
    let _ = fs::remove_file(&temp);
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&temp, path)
}
