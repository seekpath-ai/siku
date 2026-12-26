//! Client-encrypted object storage: local filesystem or an S3-compatible API
//! (MinIO first).
//!
//! The relay only stores opaque ciphertext. Object ids are validated and
//! account-scoped; S3 keys are `<prefix>/<account>/<object-id>`. The S3 client
//! signs requests with AWS Signature Version 4 and supports path-style
//! addressing for MinIO. Credentials are read from the process environment and
//! are never returned to clients or persisted in the relay database.

use crate::e2ee::validate_object_id;
use hmac::{Hmac, Mac};
use quick_xml::de::from_str;
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

fn validate_user_id(user_id: &str) -> Result<(), String> {
    if user_id.is_empty()
        || user_id.len() > 128
        || !user_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("invalid account id for object path".to_string());
    }
    Ok(())
}

pub struct LocalObjectStore {
    root: PathBuf,
}

impl LocalObjectStore {
    pub fn open(root: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn path(&self, user_id: &str, object_id: &str) -> Result<PathBuf, String> {
        validate_object_id(object_id)?;
        validate_user_id(user_id)?;
        Ok(self.root.join(user_id).join(object_id))
    }

    pub async fn exists(&self, user_id: &str, object_id: &str) -> bool {
        self.path(user_id, object_id)
            .map(|path| path.is_file())
            .unwrap_or(false)
    }

    pub async fn put(&self, user_id: &str, object_id: &str, bytes: &[u8]) -> Result<(), String> {
        let path = self.path(user_id, object_id)?;
        let parent = path
            .parent()
            .ok_or_else(|| "object path has no parent".to_string())?;
        fs::create_dir_all(parent).map_err(|e| format!("create object dir: {e}"))?;
        let temp = parent.join(format!(".{}.tmp", Uuid::new_v4()));
        let write_result = (|| -> Result<(), String> {
            let mut file = fs::File::create(&temp).map_err(|e| format!("create object: {e}"))?;
            file.write_all(bytes)
                .map_err(|e| format!("write object: {e}"))?;
            file.sync_all().map_err(|e| format!("sync object: {e}"))?;
            drop(file);
            fs::rename(&temp, &path).map_err(|e| format!("commit object: {e}"))
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        write_result
    }

    pub async fn get(&self, user_id: &str, object_id: &str) -> Result<Vec<u8>, String> {
        let path = self.path(user_id, object_id)?;
        let mut file = fs::File::open(&path).map_err(|e| format!("open object: {e}"))?;
        let mut out = Vec::new();
        file.read_to_end(&mut out)
            .map_err(|e| format!("read object: {e}"))?;
        Ok(out)
    }

    pub async fn remove(&self, user_id: &str, object_id: &str) -> Result<(), String> {
        let path = self.path(user_id, object_id)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("remove object: {error}")),
        }
    }

    pub async fn list_object_ids(&self, user_id: &str) -> Result<Vec<String>, String> {
        validate_user_id(user_id)?;
        let dir = self.root.join(user_id);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("list objects: {error}")),
        };
        let mut ids = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if validate_object_id(&name).is_ok() {
                ids.push(name);
            }
        }
        ids.sort();
        Ok(ids)
    }
}

struct S3Config {
    endpoint: Url,
    bucket: String,
    prefix: String,
    region: String,
    force_path_style: bool,
}

#[derive(Clone)]
struct AwsCredentials {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
    expires_at: Option<std::time::SystemTime>,
}

impl AwsCredentials {
    fn is_fresh(&self) -> bool {
        match self.expires_at {
            None => true,
            Some(expires_at) => std::time::SystemTime::now()
                .checked_add(Duration::from_secs(300))
                .map(|threshold| expires_at > threshold)
                .unwrap_or(false),
        }
    }
}

enum CredentialSource {
    Static(AwsCredentials),
    Ecs {
        uri: String,
        authorization: Option<String>,
    },
    Imds {
        endpoint: String,
    },
    WebIdentity {
        token_file: PathBuf,
        role_arn: String,
        session_name: String,
        sts_endpoint: String,
    },
}

struct CredentialProvider {
    source: CredentialSource,
    cached: tokio::sync::Mutex<Option<AwsCredentials>>,
}

#[derive(Debug, Deserialize)]
struct MetadataCredentials {
    #[serde(rename = "AccessKeyId")]
    access_key_id: String,
    #[serde(rename = "SecretAccessKey")]
    secret_access_key: String,
    #[serde(rename = "Token", alias = "SessionToken")]
    token: Option<String>,
    #[serde(rename = "Expiration")]
    expiration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StsResponse {
    #[serde(rename = "AssumeRoleWithWebIdentityResult")]
    result: StsResult,
}

#[derive(Debug, Deserialize)]
struct StsResult {
    #[serde(rename = "Credentials")]
    credentials: MetadataCredentials,
}

pub struct S3ObjectStore {
    client: Client,
    config: S3Config,
    credentials: CredentialProvider,
}

#[derive(Debug, Deserialize)]
struct ListBucketResult {
    #[serde(rename = "Contents", default)]
    contents: Vec<ListedObject>,
    #[serde(rename = "IsTruncated", default)]
    is_truncated: bool,
    #[serde(rename = "NextContinuationToken")]
    next_continuation_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListedObject {
    #[serde(rename = "Key")]
    key: String,
}

fn env_or(name: &str, fallback: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var(fallback)
                .ok()
                .filter(|value| !value.is_empty())
        })
}

fn parse_bool_env(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(default)
}

fn aws_uri_encode(value: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved || (!encode_slash && byte == b'/') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn canonical_query(query: &str) -> String {
    let mut pairs: Vec<&str> = query.split('&').filter(|part| !part.is_empty()).collect();
    pairs.sort_unstable();
    pairs.join("&")
}

impl CredentialProvider {
    fn from_env() -> anyhow::Result<Self> {
        let source = if let (Some(access_key), Some(secret_key)) = (
            env_or("RELAY_S3_ACCESS_KEY", "AWS_ACCESS_KEY_ID"),
            env_or("RELAY_S3_SECRET_KEY", "AWS_SECRET_ACCESS_KEY"),
        ) {
            CredentialSource::Static(AwsCredentials {
                access_key,
                secret_key,
                session_token: env_or("RELAY_S3_SESSION_TOKEN", "AWS_SESSION_TOKEN"),
                expires_at: None,
            })
        } else if env_or("RELAY_S3_ACCESS_KEY", "AWS_ACCESS_KEY_ID").is_some()
            || env_or("RELAY_S3_SECRET_KEY", "AWS_SECRET_ACCESS_KEY").is_some()
        {
            anyhow::bail!(
                "RELAY_S3_ACCESS_KEY/AWS_ACCESS_KEY_ID and RELAY_S3_SECRET_KEY/AWS_SECRET_ACCESS_KEY must be set together"
            );
        } else if let Some(relative) =
            std::env::var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
                .ok()
                .filter(|value| !value.is_empty())
        {
            let uri = if relative.starts_with('/') {
                format!("http://169.254.170.2{relative}")
            } else {
                format!("http://169.254.170.2/{relative}")
            };
            CredentialSource::Ecs {
                uri,
                authorization: container_authorization_token(),
            }
        } else if let Some(full) = std::env::var("AWS_CONTAINER_CREDENTIALS_FULL_URI")
            .ok()
            .filter(|value| !value.is_empty())
        {
            CredentialSource::Ecs {
                uri: full,
                authorization: container_authorization_token(),
            }
        } else if let (Some(token_file), Some(role_arn)) = (
            std::env::var("AWS_WEB_IDENTITY_TOKEN_FILE")
                .ok()
                .filter(|value| !value.is_empty()),
            std::env::var("AWS_ROLE_ARN")
                .ok()
                .filter(|value| !value.is_empty()),
        ) {
            CredentialSource::WebIdentity {
                token_file: PathBuf::from(token_file),
                role_arn,
                session_name: std::env::var("AWS_ROLE_SESSION_NAME")
                    .ok()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "siku-relay".to_string()),
                sts_endpoint: std::env::var("AWS_STS_ENDPOINT")
                    .ok()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "https://sts.amazonaws.com".to_string()),
            }
        } else {
            if parse_bool_env("AWS_EC2_METADATA_DISABLED", false) {
                anyhow::bail!("no S3 credentials and EC2 metadata is disabled");
            }
            CredentialSource::Imds {
                endpoint: std::env::var("AWS_EC2_METADATA_ENDPOINT")
                    .ok()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "http://169.254.169.254".to_string()),
            }
        };
        Ok(Self {
            source,
            cached: tokio::sync::Mutex::new(None),
        })
    }

    async fn get(&self, client: &Client) -> Result<AwsCredentials, String> {
        let mut cached = self.cached.lock().await;
        if let Some(credentials) = cached.as_ref() {
            if credentials.is_fresh() {
                return Ok(credentials.clone());
            }
        }
        let credentials = self.fetch(client).await?;
        *cached = Some(credentials.clone());
        Ok(credentials)
    }

    async fn fetch(&self, client: &Client) -> Result<AwsCredentials, String> {
        match &self.source {
            CredentialSource::Static(credentials) => Ok(credentials.clone()),
            CredentialSource::Ecs {
                uri,
                authorization,
            } => {
                let mut request = client.get(uri);
                if let Some(authorization) = authorization {
                    request = request.header("authorization", authorization);
                }
                let response = request
                    .send()
                    .await
                    .map_err(|e| format!("ECS credentials request failed: {e}"))?;
                if !response.status().is_success() {
                    return Err(format!(
                        "ECS credentials failed with {}: {}",
                        response.status(),
                        response.text().await.unwrap_or_default()
                    ));
                }
                let body = response
                    .text()
                    .await
                    .map_err(|e| format!("read ECS credentials: {e}"))?;
                let parsed: MetadataCredentials = serde_json::from_str(&body)
                    .map_err(|e| format!("parse ECS credentials: {e}"))?;
                Ok(credentials_from_metadata(parsed))
            }
            CredentialSource::Imds { endpoint } => {
                let endpoint = endpoint.trim_end_matches('/');
                let token = match client
                    .put(format!("{endpoint}/latest/api/token"))
                    .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
                    .send()
                    .await
                {
                    Ok(response) if response.status().is_success() => {
                        Some(response.text().await.unwrap_or_default())
                    }
                    Ok(_) | Err(_) => None,
                };
                let mut role_request =
                    client.get(format!("{endpoint}/latest/meta-data/iam/security-credentials/"));
                let mut credentials_request = |role: &str| {
                    let mut request = client.get(format!(
                        "{endpoint}/latest/meta-data/iam/security-credentials/{role}"
                    ));
                    if let Some(token) = token.as_ref() {
                        request = request.header("x-aws-ec2-metadata-token", token);
                    }
                    request
                };
                if let Some(token) = token.as_ref() {
                    role_request = role_request.header("x-aws-ec2-metadata-token", token);
                }
                let role_response = role_request
                    .send()
                    .await
                    .map_err(|e| format!("IMDS role request failed: {e}"))?;
                if !role_response.status().is_success() {
                    return Err(format!(
                        "IMDS role lookup failed with {}: {}",
                        role_response.status(),
                        role_response.text().await.unwrap_or_default()
                    ));
                }
                let roles = role_response.text().await.unwrap_or_default();
                let role = roles
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .ok_or_else(|| "IMDS returned no IAM role".to_string())?
                    .trim()
                    .to_string();
                let response = credentials_request(&role)
                    .send()
                    .await
                    .map_err(|e| format!("IMDS credentials request failed: {e}"))?;
                if !response.status().is_success() {
                    return Err(format!(
                        "IMDS credentials failed with {}: {}",
                        response.status(),
                        response.text().await.unwrap_or_default()
                    ));
                }
                let body = response
                    .text()
                    .await
                    .map_err(|e| format!("read IMDS credentials: {e}"))?;
                let parsed: MetadataCredentials = serde_json::from_str(&body)
                    .map_err(|e| format!("parse IMDS credentials: {e}"))?;
                Ok(credentials_from_metadata(parsed))
            }
            CredentialSource::WebIdentity {
                token_file,
                role_arn,
                session_name,
                sts_endpoint,
            } => {
                let token = tokio::fs::read_to_string(token_file)
                    .await
                    .map_err(|e| format!("read web identity token: {e}"))?;
                let response = client
                    .post(sts_endpoint)
                    .form(&[
                        ("Action", "AssumeRoleWithWebIdentity"),
                        ("Version", "2011-06-15"),
                        ("RoleArn", role_arn.as_str()),
                        ("RoleSessionName", session_name.as_str()),
                        ("WebIdentityToken", token.trim()),
                    ])
                    .send()
                    .await
                    .map_err(|e| format!("STS web identity request failed: {e}"))?;
                if !response.status().is_success() {
                    return Err(format!(
                        "STS web identity failed with {}: {}",
                        response.status(),
                        response.text().await.unwrap_or_default()
                    ));
                }
                let body = response
                    .text()
                    .await
                    .map_err(|e| format!("read STS response: {e}"))?;
                let parsed: StsResponse = quick_xml::de::from_str(&body)
                    .map_err(|e| format!("parse STS response: {e}"))?;
                Ok(credentials_from_metadata(parsed.result.credentials))
            }
        }
    }
}

fn container_authorization_token() -> Option<String> {
    if let Some(token) = env_or("AWS_CONTAINER_AUTHORIZATION_TOKEN", "") {
        return Some(token);
    }
    env_or("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|token| token.trim().to_string())
}

fn credentials_from_metadata(metadata: MetadataCredentials) -> AwsCredentials {
    let expires_at = metadata.expiration.as_deref().and_then(|value| {
        chrono::DateTime::parse_from_rfc3339(value).ok().and_then(|time| {
            u64::try_from(time.timestamp())
                .ok()
                .and_then(|seconds| std::time::UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
        })
    });
    AwsCredentials {
        access_key: metadata.access_key_id,
        secret_key: metadata.secret_access_key,
        session_token: metadata.token.filter(|value| !value.is_empty()),
        expires_at,
    }
}

impl S3Config {
    fn from_env() -> anyhow::Result<Self> {
        let endpoint = std::env::var("RELAY_S3_ENDPOINT")
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("RELAY_S3_ENDPOINT is required for S3/MinIO storage"))?;
        let endpoint = Url::parse(&endpoint)
            .map_err(|e| anyhow::anyhow!("invalid RELAY_S3_ENDPOINT: {e}"))?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            anyhow::bail!("RELAY_S3_ENDPOINT must be http:// or https://");
        }
        let bucket = std::env::var("RELAY_S3_BUCKET")
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("RELAY_S3_BUCKET is required for S3/MinIO storage"))?;
        if bucket.contains('/') {
            anyhow::bail!("RELAY_S3_BUCKET must not contain '/'");
        }
        let prefix = std::env::var("RELAY_S3_PREFIX")
            .ok()
            .unwrap_or_else(|| "siku-e2ee/v1".to_string())
            .trim_matches('/')
            .to_string();
        let region = std::env::var("RELAY_S3_REGION")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "us-east-1".to_string());
        Ok(Self {
            endpoint,
            bucket,
            prefix,
            region,
            force_path_style: parse_bool_env("RELAY_S3_FORCE_PATH_STYLE", true),
        })
    }
}

impl S3ObjectStore {
    pub fn open_from_env() -> anyhow::Result<Self> {
        let config = S3Config::from_env()?;
        let credentials = CredentialProvider::from_env()?;
        let timeout_secs = std::env::var("RELAY_S3_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(30);
        let client = Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| anyhow::anyhow!("create S3 HTTP client: {e}"))?;
        Ok(Self {
            client,
            config,
            credentials,
        })
    }

    fn host_header(url: &Url) -> String {
        let host = url.host_str().unwrap_or_default();
        match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        }
    }

    fn key_path(&self, rest: &str) -> String {
        let prefix = self.config.prefix.trim_matches('/');
        let rest = rest.trim_matches('/');
        if prefix.is_empty() {
            rest.to_string()
        } else if rest.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}/{rest}")
        }
    }

    fn build_url(&self, key: &str, query: Option<&str>) -> Result<Url, String> {
        let mut url = self.config.endpoint.clone();
        let base = url.path().trim_end_matches('/').to_string();
        if self.config.force_path_style {
            let path = format!("{base}/{}/{}", self.config.bucket, key.trim_matches('/'));
            url.set_path(&path);
        } else {
            let host = url.host_str().ok_or_else(|| "S3 endpoint has no host".to_string())?;
            let bucket_host = format!("{}.{}", self.config.bucket, host);
            url.set_host(Some(&bucket_host))
                .map_err(|e| format!("set S3 bucket host: {e}"))?;
            let path = format!("{base}/{}", key.trim_matches('/'));
            url.set_path(&path);
        }
        url.set_query(query);
        Ok(url)
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response, String> {
        let credentials = self.credentials.get(&self.client).await?;
        let payload = body.as_deref().unwrap_or(&[]);
        let payload_hash = hex::encode(Sha256::digest(payload));
        let now = chrono::Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date = now.format("%Y%m%d").to_string();
        let host = Self::host_header(&url);
        let query = canonical_query(url.query().unwrap_or(""));
        let mut headers: Vec<(&str, String)> = vec![
            ("host", host.clone()),
            ("x-amz-content-sha256", payload_hash.clone()),
            ("x-amz-date", amz_date.clone()),
        ];
        if let Some(token) = &credentials.session_token {
            headers.push(("x-amz-security-token", token.clone()));
        }
        headers.sort_by(|left, right| left.0.cmp(right.0));
        let canonical_headers = headers
            .iter()
            .map(|(name, value)| format!("{name}:{}\n", value.trim()))
            .collect::<String>();
        let signed_headers = headers
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(";");
        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method.as_str(),
            url.path(),
            query,
            canonical_headers,
            signed_headers,
            payload_hash
        );
        let scope = format!(
            "{}/{}/s3/aws4_request",
            date, self.config.region
        );
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            amz_date,
            scope,
            hex::encode(Sha256::digest(canonical_request.as_bytes()))
        );
        fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
            type HmacSha256 = Hmac<Sha256>;
            let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        }
        let date_key = hmac(
            format!("AWS4{}", credentials.secret_key).as_bytes(),
            date.as_bytes(),
        );
        let region_key = hmac(&date_key, self.config.region.as_bytes());
        let service_key = hmac(&region_key, b"s3");
        let signing_key = hmac(&service_key, b"aws4_request");
        let signature = hex::encode(hmac(&signing_key, string_to_sign.as_bytes()));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            credentials.access_key, scope, signed_headers, signature
        );
        let mut request = self
            .client
            .request(method, url)
            .header("host", host)
            .header("x-amz-content-sha256", payload_hash)
            .header("x-amz-date", amz_date)
            .header("authorization", authorization);
        if let Some(token) = &credentials.session_token {
            request = request.header("x-amz-security-token", token);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        request
            .send()
            .await
            .map_err(|e| format!("S3 request failed: {e}"))
    }

    fn key_for(&self, user_id: &str, object_id: &str) -> Result<String, String> {
        validate_user_id(user_id)?;
        validate_object_id(object_id)?;
        Ok(self.key_path(&format!("{user_id}/{object_id}")))
    }

    pub async fn exists(&self, user_id: &str, object_id: &str) -> bool {
        let Ok(key) = self.key_for(user_id, object_id) else {
            return false;
        };
        let Ok(url) = self.build_url(&key, None) else {
            return false;
        };
        match self.send(Method::HEAD, url, None).await {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }

    pub async fn put(&self, user_id: &str, object_id: &str, bytes: &[u8]) -> Result<(), String> {
        let key = self.key_for(user_id, object_id)?;
        let url = self.build_url(&key, None)?;
        let response = self
            .send(Method::PUT, url, Some(bytes.to_vec()))
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!(
                "S3 PUT failed with {}: {}",
                response.status(),
                response.text().await.unwrap_or_default()
            ))
        }
    }

    pub async fn get(&self, user_id: &str, object_id: &str) -> Result<Vec<u8>, String> {
        let key = self.key_for(user_id, object_id)?;
        let url = self.build_url(&key, None)?;
        let response = self.send(Method::GET, url, None).await?;
        if response.status().is_success() {
            response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|e| format!("read S3 object: {e}"))
        } else if response.status() == StatusCode::NOT_FOUND {
            Err("object data not found".to_string())
        } else {
            Err(format!(
                "S3 GET failed with {}: {}",
                response.status(),
                response.text().await.unwrap_or_default()
            ))
        }
    }

    pub async fn remove(&self, user_id: &str, object_id: &str) -> Result<(), String> {
        let key = self.key_for(user_id, object_id)?;
        let url = self.build_url(&key, None)?;
        let response = self.send(Method::DELETE, url, None).await?;
        if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(format!(
                "S3 DELETE failed with {}: {}",
                response.status(),
                response.text().await.unwrap_or_default()
            ))
        }
    }

    pub async fn list_object_ids(&self, user_id: &str) -> Result<Vec<String>, String> {
        validate_user_id(user_id)?;
        let prefix = if self.config.prefix.trim_matches('/').is_empty() {
            format!("{user_id}/")
        } else {
            format!(
                "{}/{}/",
                self.config.prefix.trim_matches('/'),
                user_id
            )
        };
        let mut continuation: Option<String> = None;
        let mut ids = Vec::new();
        loop {
            let mut query = BTreeMap::new();
            query.insert("list-type".to_string(), "2".to_string());
            query.insert("max-keys".to_string(), "1000".to_string());
            query.insert("prefix".to_string(), prefix.clone());
            if let Some(token) = continuation.as_ref() {
                query.insert("continuation-token".to_string(), token.clone());
            }
            let query_string = query
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}={}",
                        aws_uri_encode(key, true),
                        aws_uri_encode(value, true)
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            let mut url = if self.config.force_path_style {
                let mut url = self.config.endpoint.clone();
                let base = url.path().trim_end_matches('/').to_string();
                url.set_path(&format!("{base}/{}", self.config.bucket));
                url
            } else {
                self.build_url("", None)?
            };
            url.set_query(Some(&query_string));
            let response = self.send(Method::GET, url, None).await?;
            if !response.status().is_success() {
                return Err(format!(
                    "S3 LIST failed with {}: {}",
                    response.status(),
                    response.text().await.unwrap_or_default()
                ));
            }
            let body = response
                .text()
                .await
                .map_err(|e| format!("read S3 list response: {e}"))?;
            let page: ListBucketResult = from_str(&body)
                .map_err(|e| format!("parse S3 list response: {e}"))?;
            for object in page.contents {
                if let Some(id) = object.key.strip_prefix(&prefix) {
                    if validate_object_id(id).is_ok() {
                        ids.push(id.to_string());
                    }
                }
            }
            if !page.is_truncated {
                break;
            }
            continuation = page.next_continuation_token;
            if continuation.is_none() {
                break;
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }
}

pub enum ObjectStore {
    Local(LocalObjectStore),
    S3(S3ObjectStore),
}

impl ObjectStore {
    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::S3(_) => "s3",
        }
    }

    pub fn open(root: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let backend = std::env::var("RELAY_OBJECT_STORE")
            .unwrap_or_else(|_| "local".to_string())
            .to_ascii_lowercase();
        match backend.as_str() {
            "" | "local" => Ok(Self::Local(LocalObjectStore::open(root)?)),
            "s3" | "minio" | "oss" => Ok(Self::S3(S3ObjectStore::open_from_env()?)),
            other => anyhow::bail!("unsupported RELAY_OBJECT_STORE={other}"),
        }
    }

    pub async fn exists(&self, user_id: &str, object_id: &str) -> bool {
        match self {
            Self::Local(store) => store.exists(user_id, object_id).await,
            Self::S3(store) => store.exists(user_id, object_id).await,
        }
    }

    pub async fn put(&self, user_id: &str, object_id: &str, bytes: &[u8]) -> Result<(), String> {
        match self {
            Self::Local(store) => store.put(user_id, object_id, bytes).await,
            Self::S3(store) => store.put(user_id, object_id, bytes).await,
        }
    }

    pub async fn get(&self, user_id: &str, object_id: &str) -> Result<Vec<u8>, String> {
        match self {
            Self::Local(store) => store.get(user_id, object_id).await,
            Self::S3(store) => store.get(user_id, object_id).await,
        }
    }

    pub async fn remove(&self, user_id: &str, object_id: &str) -> Result<(), String> {
        match self {
            Self::Local(store) => store.remove(user_id, object_id).await,
            Self::S3(store) => store.remove(user_id, object_id).await,
        }
    }

    pub async fn list_object_ids(&self, user_id: &str) -> Result<Vec<String>, String> {
        match self {
            Self::Local(store) => store.list_object_ids(user_id).await,
            Self::S3(store) => store.list_object_ids(user_id).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_uri_encoding_keeps_slash_in_paths_and_encodes_query() {
        assert_eq!(
            aws_uri_encode("siku-e2ee/v1/user-1", false),
            "siku-e2ee/v1/user-1"
        );
        assert_eq!(
            aws_uri_encode("siku-e2ee/v1/user-1", true),
            "siku-e2ee%2Fv1%2Fuser-1"
        );
        assert_eq!(aws_uri_encode("a b/+", true), "a%20b%2F%2B");
    }

    #[test]
    fn canonical_query_sorts_and_keeps_raw_encoding() {
        assert_eq!(canonical_query("prefix=a%2Fb&list-type=2"), "list-type=2&prefix=a%2Fb");
        assert_eq!(canonical_query(""), "");
    }
    #[tokio::test]
    #[ignore = "requires a running MinIO/S3 endpoint and RELAY_OBJECT_STORE=s3"]
    async fn s3_minio_roundtrip_when_configured() {
        if std::env::var("RELAY_OBJECT_STORE").unwrap_or_default() != "s3" {
            return;
        }
        let store = ObjectStore::open("/tmp/siku-s3-contract-unused").unwrap();
        let user_id = "user-minio-test";
        let object_id = format!(
            "{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let payload = b"s3 contract payload".to_vec();

        store.put(user_id, &object_id, &payload).await.unwrap();
        assert!(store.exists(user_id, &object_id).await);
        assert_eq!(store.get(user_id, &object_id).await.unwrap(), payload);
        let objects = store.list_object_ids(user_id).await.unwrap();
        assert!(objects.contains(&object_id));
        store.remove(user_id, &object_id).await.unwrap();
        assert!(!store.exists(user_id, &object_id).await);
    }

    #[tokio::test]
    async fn imds_credentials_provider_reads_role_json() {
        use axum::routing::{get, put};
        use axum::Router;
        let app = Router::new()
            .route("/latest/api/token", put(|| async { "imds-token" }))
            .route(
                "/latest/meta-data/iam/security-credentials/",
                get(|| async { "test-role\n" }),
            )
            .route(
                "/latest/meta-data/iam/security-credentials/test-role",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "AccessKeyId": "AKIAIMDS",
                        "SecretAccessKey": "imds-secret",
                        "Token": "imds-session",
                        "Expiration": "2099-01-01T00:00:00Z"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let provider = CredentialProvider {
            source: CredentialSource::Imds {
                endpoint: format!("http://{address}"),
            },
            cached: tokio::sync::Mutex::new(None),
        };
        let credentials = provider.get(&Client::new()).await.unwrap();
        assert_eq!(credentials.access_key, "AKIAIMDS");
        assert_eq!(credentials.secret_key, "imds-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("imds-session"));
        assert!(credentials.expires_at.is_some());
    }

    #[tokio::test]
    async fn ecs_credentials_provider_reads_json() {
        use axum::routing::get;
        use axum::Router;
        let app = Router::new().route(
            "/credentials",
            get(|| async {
                axum::Json(serde_json::json!({
                    "AccessKeyId": "AKIAECS",
                    "SecretAccessKey": "ecs-secret",
                    "Token": "ecs-session",
                    "Expiration": "2099-01-01T00:00:00Z"
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let provider = CredentialProvider {
            source: CredentialSource::Ecs {
                uri: format!("http://{address}/credentials"),
                authorization: Some("container-token".to_string()),
            },
            cached: tokio::sync::Mutex::new(None),
        };
        let credentials = provider.get(&Client::new()).await.unwrap();
        assert_eq!(credentials.access_key, "AKIAECS");
        assert_eq!(credentials.secret_key, "ecs-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("ecs-session"));
    }

    #[test]
    fn sts_web_identity_xml_parses_session_token() {
        let xml = r#"
            <AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
              <AssumeRoleWithWebIdentityResult>
                <Credentials>
                  <AccessKeyId>AKIASTS</AccessKeyId>
                  <SecretAccessKey>sts-secret</SecretAccessKey>
                  <SessionToken>sts-session</SessionToken>
                  <Expiration>2099-01-01T00:00:00Z</Expiration>
                </Credentials>
              </AssumeRoleWithWebIdentityResult>
            </AssumeRoleWithWebIdentityResponse>
        "#;
        let parsed: StsResponse = quick_xml::de::from_str(xml).unwrap();
        let credentials = credentials_from_metadata(parsed.result.credentials);
        assert_eq!(credentials.access_key, "AKIASTS");
        assert_eq!(credentials.secret_key, "sts-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("sts-session"));
        assert!(credentials.expires_at.is_some());
    }

}
