use crate::AppError;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::time::Duration;

/// 不包含密钥的模型配置；密钥由部署层注入 Secret Store。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiProviderConfig {
    pub provider: AiProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub embedding_model: String,
    pub api_key_env: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_max_retries() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProviderKind {
    OpenAiCompatible,
    Ollama,
    Deterministic,
}

impl AiProviderKind {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::Ollama => "ollama",
            Self::Deterministic => "deterministic",
        }
    }
}

impl FromStr for AiProviderKind {
    type Err = AppError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "openai_compatible" => Ok(Self::OpenAiCompatible),
            "ollama" => Ok(Self::Ollama),
            "deterministic" => Ok(Self::Deterministic),
            _ => Err(AppError::Validation(format!("未知 AI Provider：{value}"))),
        }
    }
}

impl AiProviderConfig {
    pub fn validate(&self) -> Result<(), AppError> {
        if self.base_url.trim().is_empty()
            || self.base_url.len() > 2_048
            || self.base_url.contains('?')
            || self.base_url.contains('#')
        {
            return Err(AppError::Validation("AI Provider base_url 不合法".into()));
        }
        if !matches!(self.base_url.as_str(), "http://" | "https://") {
            let parsed = reqwest::Url::parse(&self.base_url)
                .map_err(|_| AppError::Validation("AI Provider base_url 不合法".into()))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(AppError::Validation("AI Provider 仅支持 HTTP(S)".into()));
            }
        }
        if self.model.trim().is_empty() || self.model.len() > 200 {
            return Err(AppError::Validation(
                "AI Provider 模型不能为空或过长".into(),
            ));
        }
        if self.provider != AiProviderKind::Deterministic
            && (self.embedding_model.trim().is_empty() || self.embedding_model.len() > 200)
        {
            return Err(AppError::Validation(
                "AI Provider 嵌入模型不能为空或过长".into(),
            ));
        }
        if self.api_key_env.trim().is_empty()
            || self.api_key_env.len() > 128
            || !self
                .api_key_env
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(AppError::Validation("api_key_env 必须是环境变量名".into()));
        }
        if !(100..=600_000).contains(&self.timeout_ms) || self.max_retries > 5 {
            return Err(AppError::Validation(
                "AI Provider 超时或重试配置超出范围".into(),
            ));
        }
        Ok(())
    }

    pub fn redacted(&self) -> AiProviderPublicConfig {
        AiProviderPublicConfig {
            provider: self.provider,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            embedding_model: self.embedding_model.clone(),
            api_key_env: self.api_key_env.clone(),
            timeout_ms: self.timeout_ms,
            max_retries: self.max_retries,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiProviderPublicConfig {
    pub provider: AiProviderKind,
    pub base_url: String,
    pub model: String,
    pub embedding_model: String,
    pub api_key_env: String,
    pub timeout_ms: u64,
    pub max_retries: u32,
}

impl AiProviderPublicConfig {
    pub fn uploads_data(&self) -> bool {
        if self.provider != AiProviderKind::Ollama {
            return true;
        }
        !reqwest::Url::parse(&self.base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiChatRequest {
    #[serde(default)]
    pub messages: Vec<AiMessage>,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
}

fn default_temperature() -> f64 {
    0.0
}

fn default_max_tokens() -> u32 {
    1_024
}

impl AiChatRequest {
    pub fn validate(&self) -> Result<(), AppError> {
        if self.messages.is_empty()
            || self.messages.len() > 64
            || self.messages.iter().any(|message| {
                message.content.is_empty()
                    || message.content.len() > 200_000
                    || !matches!(
                        message.role,
                        AiMessageRole::System | AiMessageRole::User | AiMessageRole::Assistant
                    )
            })
            || !(0.0..=2.0).contains(&self.temperature)
            || self.max_tokens == 0
            || self.max_tokens > 32_768
        {
            return Err(AppError::Validation("AI 对话请求超出允许范围".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiMessageRole {
    System,
    User,
    Assistant,
}

impl AiMessageRole {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiMessage {
    pub role: AiMessageRole,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiChatResponse {
    pub content: String,
    pub model: String,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiEmbeddingResponse {
    pub model: String,
    pub vectors: Vec<Vec<f32>>,
}

#[async_trait::async_trait]
pub trait AiProvider: Send + Sync {
    fn kind(&self) -> AiProviderKind;
    async fn chat(&self, request: &AiChatRequest) -> Result<AiChatResponse, AppError>;
    async fn embeddings(
        &self,
        model: &str,
        inputs: &[String],
    ) -> Result<AiEmbeddingResponse, AppError>;
}

#[derive(Clone)]
pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    config: AiProviderPublicConfig,
    credentials: Option<String>,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: AiProviderConfig, api_key: Option<String>) -> Result<Self, AppError> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms))
            .connect_timeout(Duration::from_millis(config.timeout_ms.min(10_000)))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| AppError::Storage(format!("创建 AI HTTP 客户端失败：{error}")))?;
        Ok(Self {
            client,
            config: config.redacted(),
            credentials: api_key.filter(|value| !value.is_empty()),
        })
    }

    fn endpoint(&self, path: &str) -> String {
        let path = if self.config.provider == AiProviderKind::Ollama {
            match path {
                "chat/completions" => "api/chat",
                "embeddings" => "api/embed",
                _ => path,
            }
        } else {
            path
        };
        format!("{}/{path}", self.config.base_url.trim_end_matches('/'))
    }

    fn request(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.post(self.endpoint(path))
    }
}

#[async_trait::async_trait]
impl AiProvider for OpenAiCompatibleProvider {
    fn kind(&self) -> AiProviderKind {
        self.config.provider
    }

    async fn chat(&self, request: &AiChatRequest) -> Result<AiChatResponse, AppError> {
        request.validate()?;
        let payload = if self.config.provider == AiProviderKind::Ollama {
            serde_json::json!({
                "model": self.config.model,
                "messages": request.messages,
                "stream": false,
                "options": { "temperature": request.temperature, "num_predict": request.max_tokens }
            })
        } else {
            serde_json::json!({
                "model": self.config.model,
                "messages": request.messages,
                "temperature": request.temperature,
                "max_tokens": request.max_tokens,
            })
        };
        let mut last_error = None;
        for attempt in 0..=self.config.max_retries {
            let response = self
                .request("chat/completions")
                .bearer_auth(self.credentials.as_deref().unwrap_or_default())
                .json(&payload)
                .send()
                .await
                .map_err(|error| AppError::Storage(format!("AI Provider 请求失败：{error}")))?;
            let status = response.status();
            if status.is_success() {
                let body: serde_json::Value = response.json().await.map_err(|error| {
                    AppError::Storage(format!("AI Provider 响应解析失败：{error}"))
                })?;
                let content = if self.config.provider == AiProviderKind::Ollama {
                    body.pointer("/message/content")
                        .and_then(serde_json::Value::as_str)
                } else {
                    body.pointer("/choices/0/message/content")
                        .and_then(serde_json::Value::as_str)
                };
                let content = content
                    .ok_or_else(|| AppError::Storage("AI Provider 未返回消息内容".into()))?;
                return Ok(AiChatResponse {
                    content: content.to_string(),
                    model: body
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(&self.config.model)
                        .to_string(),
                    prompt_tokens: body
                        .pointer("/usage/prompt_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok()),
                    completion_tokens: body
                        .pointer("/usage/completion_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok()),
                });
            }
            if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                let body = response.text().await.unwrap_or_default();
                return Err(AppError::Validation(format!(
                    "AI Provider 拒绝请求（HTTP {status}）：{}",
                    redact_error(&body, self.credentials.as_deref())
                )));
            }
            if attempt < self.config.max_retries {
                tokio::time::sleep(Duration::from_millis(100 * (attempt + 1) as u64)).await;
            }
            last_error = Some(status);
        }
        Err(AppError::Storage(format!(
            "AI Provider 重试后仍失败（HTTP {}）",
            last_error.unwrap_or(reqwest::StatusCode::BAD_GATEWAY)
        )))
    }

    async fn embeddings(
        &self,
        model: &str,
        inputs: &[String],
    ) -> Result<AiEmbeddingResponse, AppError> {
        validate_embeddings(model, inputs)?;
        let payload = serde_json::json!({ "model": model, "input": inputs });
        let response = self
            .request("embeddings")
            .bearer_auth(self.credentials.as_deref().unwrap_or_default())
            .json(&payload)
            .send()
            .await
            .map_err(|error| AppError::Storage(format!("AI Embedding 请求失败：{error}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(AppError::Validation(format!(
                "AI Embedding 拒绝请求（HTTP {status}）：{}",
                redact_error(&body, self.credentials.as_deref())
            )));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|error| AppError::Storage(format!("AI Embedding 响应解析失败：{error}")))?;
        if self.config.provider == AiProviderKind::Ollama {
            let vectors = body
                .get("embeddings")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| AppError::Storage("Ollama Embedding 响应缺少 embeddings".into()))?
                .iter()
                .map(parse_vector)
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(AiEmbeddingResponse {
                model: body
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(model)
                    .to_string(),
                vectors,
            });
        }
        let mut rows = body
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| AppError::Storage("AI Embedding 响应缺少 data".into()))?
            .iter()
            .map(|row| {
                row.get("index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>();
        let data = body
            .get("data")
            .and_then(serde_json::Value::as_array)
            .expect("checked data array");
        let mut indexed =
            rows.drain(..)
                .zip(data.iter())
                .map(|(index, row)| {
                    let vector = row
                        .get("embedding")
                        .and_then(serde_json::Value::as_array)
                        .ok_or_else(|| AppError::Storage("AI Embedding 向量格式不正确".into()))?;
                    let vector = vector
                        .iter()
                        .map(|value| {
                            value.as_f64().map(|value| value as f32).ok_or_else(|| {
                                AppError::Storage("AI Embedding 向量包含非数字".into())
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok((index, vector))
                })
                .collect::<Result<Vec<_>, AppError>>()?;
        indexed.sort_by_key(|(index, _)| *index);
        let vectors = indexed.into_iter().map(|(_, vector)| vector).collect();
        Ok(AiEmbeddingResponse {
            model: body
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(model)
                .to_string(),
            vectors,
        })
    }
}

fn parse_vector(value: &serde_json::Value) -> Result<Vec<f32>, AppError> {
    value
        .as_array()
        .ok_or_else(|| AppError::Storage("AI Embedding 向量格式不正确".into()))?
        .iter()
        .map(|value| {
            value
                .as_f64()
                .map(|value| value as f32)
                .ok_or_else(|| AppError::Storage("AI Embedding 向量包含非数字".into()))
        })
        .collect()
}

fn validate_embeddings(model: &str, inputs: &[String]) -> Result<(), AppError> {
    if model.trim().is_empty()
        || model.len() > 200
        || inputs.is_empty()
        || inputs.len() > 128
        || inputs
            .iter()
            .any(|input| input.is_empty() || input.len() > 32_768)
    {
        return Err(AppError::Validation("AI Embedding 请求超出允许范围".into()));
    }
    Ok(())
}

fn redact_error(body: &str, secret: Option<&str>) -> String {
    let mut body = body.to_string();
    if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
        body = body.replace(secret, "[REDACTED]");
    }
    body.chars().take(500).collect()
}

/// 离线确定性 Provider：核心测试和禁用云端的 Solo 部署使用。
#[derive(Debug, Default)]
pub struct DeterministicAiProvider;

#[async_trait::async_trait]
impl AiProvider for DeterministicAiProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::Deterministic
    }

    async fn chat(&self, request: &AiChatRequest) -> Result<AiChatResponse, AppError> {
        request.validate()?;
        Ok(AiChatResponse {
            content: request
                .messages
                .last()
                .map(|message| message.content.clone())
                .unwrap_or_default(),
            model: "deterministic".into(),
            prompt_tokens: None,
            completion_tokens: None,
        })
    }

    async fn embeddings(
        &self,
        _model: &str,
        inputs: &[String],
    ) -> Result<AiEmbeddingResponse, AppError> {
        validate_embeddings("deterministic", inputs)?;
        // 固定维度的确定性哈希词袋：维度必须与输入批次无关，否则批量索引
        // 与单条查询得到的向量维度不同，RAG 检索时 cosine 无法比较，全部落空。
        Ok(AiEmbeddingResponse {
            model: "deterministic".into(),
            vectors: inputs
                .iter()
                .map(|input| {
                    let mut vector = vec![0.0f32; DETERMINISTIC_EMBEDDING_DIM];
                    for token in tokenize(input) {
                        let bucket = (stable_hash(&token) as usize) % DETERMINISTIC_EMBEDDING_DIM;
                        vector[bucket] += 1.0;
                    }
                    vector
                })
                .collect(),
        })
    }
}

/// 确定性离线 Embedding 的固定维度。
const DETERMINISTIC_EMBEDDING_DIM: usize = 256;

/// FNV-1a 64 位哈希：确定性、无随机种子，保证同一 token 永远落到同一维度桶。
fn stable_hash(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) fn tokenize(input: &str) -> Vec<String> {
    input
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .flat_map(|token| {
            let token = token.to_lowercase();
            // 中文没有空格分词；连续汉字按 2-gram 切分，使"额定电压"与
            // "电缆额定电压"能共享"额定/定电/电压"等词，离线检索才有召回。
            // 纯 ASCII（型号、数字、单位）保持整体，不拆成字符。
            if token.is_ascii() {
                vec![token]
            } else {
                let chars: Vec<char> = token.chars().collect();
                if chars.len() < 2 {
                    return vec![token];
                }
                chars
                    .windows(2)
                    .map(|pair| pair.iter().collect::<String>())
                    .collect()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_secret_material_and_invalid_transport() {
        let mut config = AiProviderConfig {
            provider: AiProviderKind::OpenAiCompatible,
            base_url: "https://example.invalid/v1".into(),
            model: "test".into(),
            embedding_model: "test-embed".into(),
            api_key_env: "CABLEPILOT_AI_KEY".into(),
            timeout_ms: 1_000,
            max_retries: 0,
        };
        assert!(config.validate().is_ok());
        assert!(config.redacted().uploads_data());
        config.provider = AiProviderKind::Ollama;
        config.base_url = "http://127.0.0.1:11434".into();
        assert!(!config.redacted().uploads_data());
        config.base_url = "https://remote.invalid".into();
        assert!(config.redacted().uploads_data());
        config.provider = AiProviderKind::OpenAiCompatible;
        config.base_url = "https://example.invalid/v1".into();
        assert!(!serde_json::to_string(&config.redacted())
            .unwrap()
            .contains("\"api_key\":"));
        config.base_url = "file:///tmp".into();
        assert!(config.validate().is_err());
        config.base_url = "https://example.invalid/v1?key=secret".into();
        assert!(config.validate().is_err());
        config.base_url = "https://example.invalid/v1".into();
        config.api_key_env = "KEY=secret".into();
        assert!(config.validate().is_err());
    }

    #[tokio::test]
    async fn deterministic_provider_produces_stable_sparse_vectors() {
        let provider = DeterministicAiProvider;
        let response = provider
            .embeddings("local", &["Cable Cable 12m".into(), "Cable".into()])
            .await
            .unwrap();
        // 维度固定且与输入批次无关，批量索引与单条查询才能做 cosine 比较。
        assert_eq!(response.vectors[0].len(), DETERMINISTIC_EMBEDDING_DIM);
        assert_eq!(response.vectors[1].len(), DETERMINISTIC_EMBEDDING_DIM);
        let cable_bucket = stable_hash("cable") as usize % DETERMINISTIC_EMBEDDING_DIM;
        assert_eq!(response.vectors[0][cable_bucket], 2.0);
        assert_eq!(response.vectors[1][cable_bucket], 1.0);
        // 同一文本单独查询的向量必须与批量索引时的向量一致。
        let single = provider
            .embeddings("local", &["Cable".into()])
            .await
            .unwrap();
        assert_eq!(single.vectors[0], response.vectors[1]);
        let mut request = AiChatRequest {
            messages: vec![AiMessage {
                role: AiMessageRole::User,
                content: "hello".into(),
            }],
            temperature: 0.0,
            max_tokens: 10,
        };
        assert_eq!(provider.chat(&request).await.unwrap().content, "hello");
        request.max_tokens = 0;
        assert!(provider.chat(&request).await.is_err());
    }

    #[tokio::test]
    async fn compatible_provider_sorts_embeddings_and_reports_kind() {
        let (base_url, request) = mock_server(
            "{\"data\":[{\"index\":1,\"embedding\":[0,1]},{\"index\":0,\"embedding\":[1,0]}]}",
        )
        .await;
        let provider = OpenAiCompatibleProvider::new(
            AiProviderConfig {
                provider: AiProviderKind::OpenAiCompatible,
                base_url,
                model: "chat".into(),
                embedding_model: "embed".into(),
                api_key_env: "UNUSED_KEY".into(),
                timeout_ms: 2_000,
                max_retries: 0,
            },
            None,
        )
        .unwrap();
        let response = provider
            .embeddings("embed", &["first".into(), "second".into()])
            .await
            .unwrap();
        assert_eq!(response.vectors, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        assert_eq!(provider.kind(), AiProviderKind::OpenAiCompatible);
        let request = request.await.unwrap();
        assert!(request.starts_with("POST /embeddings HTTP/1.1\r\n"));
        assert!(request.contains("\"input\":[\"first\",\"second\"]"));
    }

    #[tokio::test]
    async fn ollama_provider_uses_native_chat_contract() {
        let (base_url, request) =
            mock_server("{\"model\":\"local\",\"message\":{\"content\":\"answer\"}}").await;
        let provider = OpenAiCompatibleProvider::new(
            AiProviderConfig {
                provider: AiProviderKind::Ollama,
                base_url,
                model: "local".into(),
                embedding_model: "local".into(),
                api_key_env: "UNUSED_KEY".into(),
                timeout_ms: 2_000,
                max_retries: 0,
            },
            None,
        )
        .unwrap();
        let response = provider
            .chat(&AiChatRequest {
                messages: vec![AiMessage {
                    role: AiMessageRole::User,
                    content: "hello".into(),
                }],
                temperature: 0.0,
                max_tokens: 10,
            })
            .await
            .unwrap();
        assert_eq!(response.content, "answer");
        assert_eq!(provider.kind(), AiProviderKind::Ollama);
        let request = request.await.unwrap();
        assert!(request.starts_with("POST /api/chat HTTP/1.1\r\n"));
        assert!(request.contains("\"stream\":false"));
        assert!(request.contains("\"num_predict\":10"));
    }

    async fn mock_server(response: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            let header_end = loop {
                let count = stream.read(&mut buffer).await.unwrap();
                if count == 0 {
                    panic!("mock request ended before headers");
                }
                request.extend_from_slice(&buffer[..count]);
                if let Some(index) = request.windows(4).position(|value| value == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = std::str::from_utf8(&request[..header_end]).unwrap();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                })
                .unwrap_or_default();
            while request.len() < header_end + content_length {
                let count = stream.read(&mut buffer).await.unwrap();
                if count == 0 {
                    panic!("mock request ended before body");
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}"), task)
    }
}
