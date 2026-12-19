use crate::uploader::bilibili::Studio;
use crate::uploader::util::SubmitOption;
use crate::{Stream, error};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::io::{ErrorKind, Read};
use std::ops::DerefMut;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

pub mod bilibili;
pub mod credential;
pub mod line;
pub mod season;
pub mod util;

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Uploader {
    Upos,
    Kodo,
    Bos,
    Gcs,
    Cos,
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub account: Account,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    pub user: Option<User>,
    pub line: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// 上传分片大小（字节）；不填时使用服务端返回值
    #[serde(default)]
    pub chunk_size: Option<usize>,
    #[serde(default = "default_submit")]
    pub submit: SubmitOption,
    pub streamers: HashMap<String, Studio>,
}

fn default_limit() -> usize {
    3
}

fn default_submit() -> SubmitOption {
    SubmitOption::App
}

pub fn load_config(config: &Path) -> error::Result<Config> {
    let file = std::fs::File::open(config).map_err(|e| {
        error::Kind::Custom(format!("无法打开配置文件 '{}': {}", config.display(), e))
    })?;

    let config: Config = serde_yaml::from_reader(file)
        .map_err(|e| {
            let location = e.location()
                .map(|loc| format!(" (第 {} 行，第 {} 列)", loc.line(), loc.column()))
                .unwrap_or_default();
            error::Kind::Custom(
                format!(
                    "配置文件 '{}' 格式错误{}: {}\n\n提示：请检查 YAML 格式是否正确（缩进、冒号、引号等），参考示例: examples/config.yaml.example",
                    config.display(),
                    location,
                    e
                )
            )
        })?;
    Ok(config)
}

pub struct VideoStream {
    pub capacity: usize,
    buffer: Vec<u8>,
    pub file: std::fs::File,
}

impl VideoStream {
    pub fn with_capacity(file: std::fs::File, capacity: usize) -> Self {
        // self.capacity = capacity;
        // self.buffer = vec![0u8; capacity];
        // self.buf = BytesMut::with_capacity(capacity);
        VideoStream {
            capacity,
            buffer: vec![0u8; capacity],
            file,
        }
    }

    pub fn read(&mut self) -> io::Result<Option<Bytes>> {
        let mut len = 0;
        let mut buf = self.buffer.deref_mut();
        while !buf.is_empty() {
            match self.file.read(buf) {
                Ok(0) => break,
                Ok(n) => {
                    let tmp = buf;
                    len += n;
                    buf = &mut tmp[n..];
                }
                Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if len == 0 {
            Ok(None)
        } else {
            Ok(Some(Bytes::copy_from_slice(&self.buffer[..len])))
        }
    }
}

impl Stream for VideoStream {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.read()? {
            None => Poll::Ready(None),
            Some(b) => Poll::Ready(Some(Ok(b))),
        }
    }
}

pub struct VideoFile {
    pub total_size: u64,
    pub file_name: String,
    pub filepath: std::path::PathBuf,
    pub file: std::fs::File,
}

impl VideoFile {
    pub fn new(filepath: &std::path::Path) -> io::Result<Self> {
        let file = std::fs::File::open(filepath)?;
        let total_size = file.metadata()?.len();
        let file_name = filepath
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "the path terminates in .."))?;
        Ok(Self {
            file,
            // capacity: 10485760,
            total_size,
            file_name: file_name.into(),
            filepath: filepath.into(),
        })
    }

    pub fn get_stream(&self, capacity: usize) -> io::Result<VideoStream> {
        Ok(VideoStream::with_capacity(self.file.try_clone()?, capacity))
    }
}

#[cfg(test)]
mod tests {
    use super::{Account, User};

    #[test]
    fn account_debug_redacts_password() {
        let user = User {
            account: Account {
                username: "alice".to_string(),
                password: "super-secret-password".to_string(),
            },
        };
        let rendered = format!("{user:?}");
        assert!(rendered.contains("alice"));
        assert!(rendered.contains("[redacted]"));
        assert!(!rendered.contains("super-secret-password"));
    }
}
