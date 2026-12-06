use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ring::aead::{LessSafeKey, Nonce, UnboundKey, AES_256_GCM, Aad};
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_store::StoreExt;
use tokio::time::{sleep, Duration};

// Simple in-memory state for the current session
pub struct AppState {
    pub app: AppHandle,
    pub current_account: Mutex<Option<Account>>,
    pub current_account_id: Mutex<Option<String>>,
}

fn http_client() -> &'static reqwest::Client {
    static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("CFManager/0.2.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

async fn send_with_retry<F>(build: F) -> Result<reqwest::Response, String>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut last_err = String::new();
    for attempt in 0..3 {
        let builder = build();
        match builder.send().await {
            Ok(res) => return Ok(res),
            Err(e) => {
                last_err = e.to_string();
                if attempt < 2 {
                    sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }
    Err(format!("网络请求失败（已重试3次）: {}", last_err))
}

/// Cloudflare 认证方式
///
/// - `Token`：`Authorization: Bearer <token>`，推荐方式，可精细控制权限范围
/// - `GlobalKey`：`X-Auth-Email` + `X-Auth-Key`，全局 API 密钥，拥有账户全部权限
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    #[default]
    Token,
    GlobalKey,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub email: String,
    pub account_id: Option<String>,
    pub token_encrypted: String,
    /// 认证方式；旧数据无此字段时按 API Token 处理
    #[serde(default)]
    pub auth_type: AuthType,
    /// 自定义头像（data URL，96x96 JPEG）；旧数据无此字段时为 None
    #[serde(default)]
    pub avatar: Option<String>,
    /// 账户登录密码（AES-256-GCM 加密）；旧数据无此字段时为 None
    #[serde(default)]
    pub password_encrypted: Option<String>,
}

/// 前端提交的凭据（新增/编辑账户、验证凭据时使用）
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Credential {
    #[serde(default)]
    pub auth_type: AuthType,
    #[serde(default)]
    pub email: String,
    pub secret: String,
    /// 账户登录密码（可选；非空时加密持久化，留空则保留原值）
    #[serde(default)]
    pub password: String,
}

/// 运行期使用的认证信息（已解密）
#[derive(Debug, Clone)]
pub struct CfAuth {
    pub auth_type: AuthType,
    pub secret: String,
    pub email: String,
}

impl CfAuth {
    fn from_credential(cred: &Credential) -> Self {
        Self {
            auth_type: cred.auth_type,
            secret: cred.secret.trim().to_string(),
            email: cred.email.trim().to_string(),
        }
    }

    fn from_account(account: &Account, secret: String) -> Self {
        Self {
            auth_type: account.auth_type,
            secret,
            email: account.email.trim().to_string(),
        }
    }

    fn label(&self) -> &'static str {
        match self.auth_type {
            AuthType::Token => "API Token",
            AuthType::GlobalKey => "Global API Key",
        }
    }
}

/// 按认证方式附加请求头：
/// - API Token → `Authorization: Bearer xxx`
/// - Global API Key → `X-Auth-Email` + `X-Auth-Key`
fn apply_auth(req: reqwest::RequestBuilder, auth: &CfAuth) -> reqwest::RequestBuilder {
    match auth.auth_type {
        AuthType::Token => req.header("Authorization", format!("Bearer {}", auth.secret)),
        AuthType::GlobalKey => req
            .header("X-Auth-Email", auth.email.clone())
            .header("X-Auth-Key", auth.secret.clone()),
    }
}

/// 把 Cloudflare 的原始错误翻译成可操作的中文提示。
/// 关键场景：用户把 Global API Key 当成 API Token 提交时，Cloudflare 会返回
/// `code 6003 Invalid request headers` + `code 6111 Invalid format for Authorization header`。
fn format_cf_error(status: reqwest::StatusCode, text: &str, auth: &CfAuth) -> String {
    let lower = text.to_lowercase();
    let header_mismatch = text.contains("6111")
        || text.contains("6003")
        || lower.contains("invalid format for authorization header")
        || lower.contains("invalid request headers");

    if header_mismatch {
        return match auth.auth_type {
            AuthType::Token => format!(
                "认证失败（HTTP {}）：当前按 API Token 方式发送（Authorization: Bearer ...），但 Cloudflare 判定该密钥格式不合法。\n\
                 这通常说明你填入的是 Global API Key。请把「认证方式」切换为 Global API Key，并填写 Cloudflare 登录邮箱后重试。\n\
                 原始响应：{}",
                status, text
            ),
            AuthType::GlobalKey => format!(
                "认证失败（HTTP {}）：Global API Key 必须与 Cloudflare 登录邮箱严格对应（X-Auth-Email + X-Auth-Key）。\n\
                 请确认邮箱填写正确，且密钥完整（37 位十六进制字符，可在 Dashboard → 我的个人资料 → API 令牌 页查看）。\n\
                 原始响应：{}",
                status, text
            ),
        };
    }

    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return format!(
            "认证失败（HTTP {}）：{} 无效，或缺少访问该资源的权限。\n原始响应：{}",
            status,
            auth.label(),
            text
        );
    }

    format!("HTTP {}: {}", status, text)
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PagesEnvVar {
    pub name: String,
    pub value: String,
    pub is_secret: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CloudflareResponse<T> {
    pub success: bool,
    #[serde(default, deserialize_with = "null_to_empty_vec")]
    pub errors: Vec<serde_json::Value>,
    #[serde(default, deserialize_with = "null_to_empty_vec")]
    pub messages: Vec<serde_json::Value>,
    pub result: Option<T>,
    pub result_info: Option<serde_json::Value>,
}

fn null_to_empty_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    let opt = Option::<Vec<T>>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

// AES-256-GCM encryption helpers
fn derive_key() -> [u8; 32] {
    let hash = digest(&SHA256, b"cloudflare-manager-secret-key-v1");
    let mut key = [0u8; 32];
    key.copy_from_slice(hash.as_ref());
    key
}

fn encrypt_token(token: &str) -> Result<String, String> {
    let key_bytes = derive_key();
    let unbound_key = UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|e| format!("{:?}", e))?;
    let key = LessSafeKey::new(unbound_key);
    
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes).map_err(|e| e.to_string())?;
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    
    let mut in_out = token.as_bytes().to_vec();
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
        .map_err(|e| format!("{:?}", e))?;
    
    let mut result = nonce_bytes.to_vec();
    result.extend_from_slice(&in_out);
    Ok(BASE64.encode(&result))
}

fn decrypt_token(encrypted: &str) -> Result<String, String> {
    let data = BASE64.decode(encrypted).map_err(|e| e.to_string())?;
    if data.len() < 12 + 16 {
        return Err("Invalid encrypted data".to_string());
    }
    
    let nonce_bytes: [u8; 12] = data[..12].try_into().map_err(|_| "Invalid nonce")?;
    let ciphertext = &data[12..];
    
    let key_bytes = derive_key();
    let unbound_key = UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|e| format!("{:?}", e))?;
    let key = LessSafeKey::new(unbound_key);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    
    let mut in_out = ciphertext.to_vec();
    let plaintext = key.open_in_place(nonce, Aad::empty(), &mut in_out)
        .map_err(|e| format!("{:?}", e))?;
    
    String::from_utf8(plaintext.to_vec()).map_err(|e| e.to_string())
}

fn get_store(app: &AppHandle) -> Result<std::sync::Arc<tauri_plugin_store::Store<tauri::Wry>>, String> {
    app.store("accounts.json").map_err(|e| e.to_string())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_log::Builder::new().build())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_shell::init())
        .setup(|app| {
            app.manage(AppState {
                app: app.handle().clone(),
                current_account: Mutex::new(None),
                current_account_id: Mutex::new(None),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            validate_credential,
            generate_signup_password,
            list_signup_drafts,
            save_signup_draft,
            batch_save_signup_drafts,
            get_signup_draft_password,
            set_signup_draft_status,
            delete_signup_draft,
            autofill_signup_fields,
            restore_main_window,
            open_signup_window,
            wait_for_signup_form,
            get_signup_window_status,
            retry_signup_window,
            launch_browser_assistant,
            browser_get_targets,
            fill_signup_window,
            check_signup_captcha,
            submit_signup_form,
            get_app_version,
            update_account_avatar,
            count_zones,
            save_account,
            list_accounts,
            get_account_token,
            get_account_secrets,
            delete_account,
            set_current_account,
            clear_current_account,
            get_current_account,
            list_zones,
            list_dns_records,
            add_dns_record,
            update_dns_record,
            delete_dns_record,
            purge_cache,
            cloudflare_request,
            cloudflare_request_text,
            deploy_pages_local,
            deploy_pages_zip,
            deploy_pages_wrangler,
            minimize_window,
            maximize_window,
            close_window,
            show_main_window
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

// Cloudflare HTTP helpers
async fn cf_send<T: serde::de::DeserializeOwned>(
    auth: &CfAuth,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<CloudflareResponse<T>, String> {
    let method_upper = method.to_uppercase();
    if !matches!(method_upper.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return Err(format!("Unsupported HTTP method: {}", method));
    }

    let client = http_client();
    let url = format!("https://api.cloudflare.com/client/v4{}", path);
    let auth_clone = auth.clone();
    let body_clone = body.clone();
    let method_owned = method_upper.clone();

    let res = send_with_retry(|| {
        let mut req = match method_owned.as_str() {
            "POST" => client.post(&url),
            "PUT" => client.put(&url),
            "PATCH" => client.patch(&url),
            "DELETE" => client.delete(&url),
            _ => client.get(&url),
        };
        req = apply_auth(req, &auth_clone).header("Content-Type", "application/json");
        if let Some(ref b) = body_clone {
            req = req.json(b);
        }
        req
    })
    .await?;

    let status = res.status();
    let text = res.text().await.map_err(|e| e.to_string())?;

    if !status.is_success() {
        return Err(format_cf_error(status, &text, auth));
    }

    serde_json::from_str(&text).map_err(|e| format!("JSON parse error: {} | response: {}", e, text))
}

async fn cf_get<T: serde::de::DeserializeOwned>(
    auth: &CfAuth,
    path: &str,
) -> Result<CloudflareResponse<T>, String> {
    cf_send(auth, "GET", path, None).await
}

async fn cf_post<T: serde::de::DeserializeOwned>(
    auth: &CfAuth,
    path: &str,
    body: serde_json::Value,
) -> Result<CloudflareResponse<T>, String> {
    cf_send(auth, "POST", path, Some(body)).await
}

async fn cf_patch<T: serde::de::DeserializeOwned>(
    auth: &CfAuth,
    path: &str,
    body: serde_json::Value,
) -> Result<CloudflareResponse<T>, String> {
    cf_send(auth, "PATCH", path, Some(body)).await
}

async fn cf_delete<T: serde::de::DeserializeOwned>(
    auth: &CfAuth,
    path: &str,
) -> Result<CloudflareResponse<T>, String> {
    cf_send(auth, "DELETE", path, None).await
}

// Commands
/// 校验凭据是否可用。
/// - API Token：调用 `/user/tokens/verify`（Token 专用接口）
/// - Global API Key：调用 `/user`（该接口不接受 Bearer Token，必须用邮箱 + 密钥头）
#[tauri::command]
async fn validate_credential(
    credential: Credential,
) -> Result<CloudflareResponse<serde_json::Value>, String> {
    let auth = CfAuth::from_credential(&credential);
    if auth.secret.is_empty() {
        return Err("凭据不能为空".to_string());
    }
    match auth.auth_type {
        AuthType::Token => cf_get(&auth, "/user/tokens/verify").await,
        AuthType::GlobalKey => {
            if auth.email.is_empty() {
                return Err("使用 Global API Key 时必须填写 Cloudflare 登录邮箱".to_string());
            }
            cf_get(&auth, "/user").await
        }
    }
}

#[tauri::command]
fn get_app_version() -> String {
    // 编译期取自 Cargo.toml，与 tauri.conf.json 保持一致（Tauri 对两者不一致会告警）
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
async fn save_account(
    app: AppHandle,
    mut account: Account,
    credential: Credential,
) -> Result<Account, String> {
    // 以凭据为准同步认证方式与邮箱，避免前后端字段不一致
    account.auth_type = credential.auth_type;
    if !credential.email.trim().is_empty() {
        account.email = credential.email.trim().to_string();
    }
    if credential.secret.trim().is_empty() {
        return Err("API Token / Global API Key 不能为空".to_string());
    }
    if account.auth_type == AuthType::GlobalKey && account.email.trim().is_empty() {
        return Err("使用 Global API Key 时必须填写 Cloudflare 登录邮箱（与密钥对应同一个账号）".to_string());
    }

    let auth = CfAuth::from_credential(&credential);
    account.token_encrypted = encrypt_token(&auth.secret)?;
    // 登录密码：传入了新值才覆盖，留空保留原值
    if !credential.password.trim().is_empty() {
        account.password_encrypted = Some(encrypt_token(credential.password.trim())?);
    }

    // Auto-fetch Cloudflare account ID if not provided
    if account.account_id.as_deref().unwrap_or("").is_empty() {
        let resp: CloudflareResponse<Vec<serde_json::Value>> = cf_get(&auth, "/accounts").await?;
        if let Some(accounts) = resp.result {
            if let Some(first) = accounts.first() {
                if let Some(id) = first.get("id").and_then(|v| v.as_str()) {
                    account.account_id = Some(id.to_string());
                }
            }
        }
        if account.account_id.as_deref().unwrap_or("").is_empty() {
            return Err(
                "无法获取 Account ID。请确认凭据拥有“帐户 - 帐户（读取）”权限（Global API Key 默认拥有全部权限），并且 Account Resources 包含目标账户。"
                    .to_string(),
            );
        }
    }
    
    let store = get_store(&app)?;
    let mut accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    
    // Replace if exists, otherwise add
    if let Some(idx) = accounts.iter().position(|a| a.id == account.id) {
        accounts[idx] = account.clone();
    } else {
        accounts.push(account.clone());
    }
    
    store.set("accounts", serde_json::to_value(&accounts).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(account)
}

// ===== 注册向导（自动填表 + 人工验证）=====
// 边界：应用负责生成密码、保存待注册队列（密码加密存储）、用系统浏览器打开官网页面，
// 并可通过系统剪贴板 + SendKeys 把邮箱/密码自动填入注册页（仅填表，不接管提交）。
// Turnstile 人机验证、邮箱验证、提交注册，以及 Global API Key 的查看与粘贴仍由用户手动完成。
// 应用不提取验证链接、不绕过任何人机验证机制。

/// 待注册草稿（队列中的一项）。密码只存密文，明文仅在用户点“复制密码”时临时解密。
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SignupDraft {
    pub id: String,
    pub email: String,
    pub password_encrypted: String,
    /// pending（待注册）| opened（已打开官网）| key_pending（待粘贴 Key）| done（已入库）
    pub status: String,
    pub created_at: i64,
}

fn load_signup_drafts(app: &AppHandle) -> Result<Vec<SignupDraft>, String> {
    let store = get_store(app)?;
    Ok(store
        .get("signup_drafts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

fn persist_signup_drafts(app: &AppHandle, drafts: &Vec<SignupDraft>) -> Result<(), String> {
    let store = get_store(app)?;
    store.set(
        "signup_drafts",
        serde_json::to_value(drafts).map_err(|e| e.to_string())?,
    );
    store.save().map_err(|e| e.to_string())
}

/// 生成 20 位注册密码：大小写字母 + 数字 + 特殊字符，保证至少含一位数字和一位特殊字符
/// （Cloudflare 注册要求密码至少 8 位并包含数字与特殊字符）。
#[tauri::command]
fn generate_signup_password() -> Result<String, String> {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const DIGITS: &[u8] = b"0123456789";
    const SPECIALS: &[u8] = b"!@#$%^&*_-+=";
    let rng = SystemRandom::new();
    // 拒绝采样，避免取模偏差
    let pick = |rng: &SystemRandom, set: &[u8]| -> Result<u8, String> {
        let mut b = [0u8; 1];
        let limit = (256 / set.len() * set.len()) as u16;
        loop {
            rng.fill(&mut b).map_err(|e| e.to_string())?;
            if (b[0] as u16) < limit {
                return Ok(set[(b[0] as usize) % set.len()]);
            }
        }
    };
    let mut chars: Vec<u8> = Vec::with_capacity(20);
    chars.push(pick(&rng, DIGITS)?);
    chars.push(pick(&rng, SPECIALS)?);
    let all: Vec<u8> = [LETTERS, DIGITS, SPECIALS].concat();
    for _ in 0..18 {
        chars.push(pick(&rng, &all)?);
    }
    // Fisher-Yates 打乱，避免数字/特殊字符落在固定位置
    for i in (1..chars.len()).rev() {
        let mut b = [0u8; 1];
        rng.fill(&mut b).map_err(|e| e.to_string())?;
        let j = (b[0] as usize) % (i + 1);
        chars.swap(i, j);
    }
    String::from_utf8(chars).map_err(|e| e.to_string())
}

/// 基本邮箱格式校验：一个 @、@ 前后非空、域名含点且不以点开头/结尾。
fn is_valid_email(email: &str) -> bool {
    let email = email.trim();
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') || !domain.contains('.') {
        return false;
    }
    if email.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    true
}

#[tauri::command]
fn list_signup_drafts(app: AppHandle) -> Result<Vec<SignupDraft>, String> {
    load_signup_drafts(&app)
}

#[tauri::command]
fn save_signup_draft(
    app: AppHandle,
    email: String,
    password: String,
) -> Result<SignupDraft, String> {
    let email = email.trim().to_string();
    if email.is_empty() || password.is_empty() {
        return Err("邮箱和密码不能为空".to_string());
    }
    if !is_valid_email(&email) {
        return Err("邮箱格式不正确，请检查后重试".to_string());
    }

    let store = get_store(&app)?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if accounts
        .iter()
        .any(|a| a.email.eq_ignore_ascii_case(&email))
    {
        return Err(format!("邮箱 {} 已在账户库中，无需重复注册", email));
    }

    let mut drafts = load_signup_drafts(&app)?;
    // 同一邮箱重复保存视为更新密码并重置状态
    if let Some(existing) = drafts
        .iter_mut()
        .find(|d| d.email.eq_ignore_ascii_case(&email))
    {
        existing.password_encrypted = encrypt_token(&password)?;
        existing.status = "pending".to_string();
        let draft = existing.clone();
        persist_signup_drafts(&app, &drafts)?;
        return Ok(draft);
    }
    let now = chrono::Utc::now();
    // 随机后缀避免同一毫秒内连续入队导致 id 冲突
    let mut rand_bytes = [0u8; 3];
    SystemRandom::new()
        .fill(&mut rand_bytes)
        .map_err(|e| e.to_string())?;
    let suffix = rand_bytes
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    let draft = SignupDraft {
        id: format!("draft_{}_{}", now.timestamp_millis(), suffix),
        email,
        password_encrypted: encrypt_token(&password)?,
        status: "pending".to_string(),
        created_at: now.timestamp(),
    };
    drafts.push(draft.clone());
    persist_signup_drafts(&app, &drafts)?;
    Ok(draft)
}

/// 批量入队：一次保存多个邮箱。每个邮箱自动生成强密码，返回入队结果与跳过原因。
/// 已被账户库收录或队列已存在的邮箱会跳过，避免重复注册。
#[tauri::command]
fn batch_save_signup_drafts(app: AppHandle, emails: Vec<String>) -> Result<BatchSignupResult, String> {
    let store = get_store(&app)?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut drafts = load_signup_drafts(&app)?;
    let mut added = 0usize;
    let mut skipped: Vec<String> = Vec::new();

    for raw in emails {
        let email = raw.trim().to_string();
        if email.is_empty() {
            continue;
        }
        let in_accounts = accounts
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&email));
        let in_drafts = drafts
            .iter()
            .any(|d| d.email.eq_ignore_ascii_case(&email));
        if in_accounts || in_drafts || !is_valid_email(&email) {
            let reason = if in_accounts {
                "已在账户库"
            } else if in_drafts {
                "已在队列"
            } else {
                "邮箱格式错误"
            };
            skipped.push(format!("{}（{}）", email, reason));
            continue;
        }
        let password = generate_signup_password()?;
        let now = chrono::Utc::now();
        let mut rand_bytes = [0u8; 3];
        SystemRandom::new()
            .fill(&mut rand_bytes)
            .map_err(|e| e.to_string())?;
        let suffix = rand_bytes
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();
        drafts.push(SignupDraft {
            id: format!("draft_{}_{}", now.timestamp_millis(), suffix),
            email,
            password_encrypted: encrypt_token(&password)?,
            status: "pending".to_string(),
            created_at: now.timestamp(),
        });
        added += 1;
    }
    if added > 0 {
        persist_signup_drafts(&app, &drafts)?;
    }
    Ok(BatchSignupResult { added, skipped })
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BatchSignupResult {
    pub added: usize,
    pub skipped: Vec<String>,
}

#[tauri::command]
fn get_signup_draft_password(app: AppHandle, id: String) -> Result<String, String> {
    let drafts = load_signup_drafts(&app)?;
    let draft = drafts
        .iter()
        .find(|d| d.id == id)
        .ok_or_else(|| "草稿不存在".to_string())?;
    decrypt_token(&draft.password_encrypted)
}

#[tauri::command]
fn set_signup_draft_status(app: AppHandle, id: String, status: String) -> Result<(), String> {
    if !matches!(
        status.as_str(),
        "pending" | "opened" | "key_pending" | "done"
    ) {
        return Err(format!("未知状态: {}", status));
    }
    let mut drafts = load_signup_drafts(&app)?;
    let draft = drafts
        .iter_mut()
        .find(|d| d.id == id)
        .ok_or_else(|| "草稿不存在".to_string())?;
    draft.status = status;
    persist_signup_drafts(&app, &drafts)
}

#[tauri::command]
fn delete_signup_draft(app: AppHandle, id: String) -> Result<(), String> {
    let mut drafts = load_signup_drafts(&app)?;
    drafts.retain(|d| d.id != id);
    persist_signup_drafts(&app, &drafts)
}

/// 将字符串编码为 PowerShell -EncodedCommand 所需的 UTF-16LE Base64。
/// 用 EncodedCommand 传脚本可彻底规避 cmd/powershell 的引号转义问题。
fn encode_powershell_command(script: &str) -> String {
    let utf16: Vec<u16> = script.encode_utf16().collect();
    let mut bytes = Vec::with_capacity(utf16.len() * 2);
    for unit in &utf16 {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64.encode(bytes)
}

/// 自动填表：把邮箱/密码写入系统剪贴板并发送到当前前台窗口的光标处。
///
/// 关键设计（修复"卡死""粘进应用自己""不生效"三个 bug）：
/// 1. async + spawn_blocking + 15s 超时：PowerShell 不阻塞 Tauri 主线程；
/// 2. 本命令在应用窗口已最小化之后调用——此时浏览器自然成为前台窗口，
///    PowerShell 绝不尝试 AppActivate（Windows 前台锁定会让后台进程激活失败），
///    只做 Set-Clipboard + SendKeys，粘贴必然落在用户预先点好的光标处；
/// 3. 脚本不查找任何窗口、不含 "Cloudflare" 字样，不可能命中应用自身。
/// 仅填字段，不点击提交、不触碰真人验证。fields: "email" | "password" | "both"
#[tauri::command]
async fn autofill_signup_fields(
    email: String,
    password: String,
    fields: String,
) -> Result<String, String> {
    let do_email = fields == "email" || fields == "both";
    let do_password = fields == "password" || fields == "both";
    if !do_email && !do_password {
        return Err("未知的填表字段类型".to_string());
    }
    let ps_quote = |s: &str| s.replace('\'', "''");

    // 只操作剪贴板和 SendKeys：应用已最小化，浏览器是前台，光标在输入框里。
    let mut lines: Vec<String> = vec![
        "Add-Type -AssemblyName System.Windows.Forms | Out-Null".to_string(),
        "Start-Sleep -Milliseconds 300".to_string(),
    ];
    if do_email {
        lines.push(format!("Set-Clipboard -Value '{}'", ps_quote(email.trim())));
        lines.push("[System.Windows.Forms.SendKeys]::SendWait('^v')".to_string());
        lines.push("Start-Sleep -Milliseconds 300".to_string());
    }
    if do_password {
        if fields == "both" {
            // Email and password boxes are adjacent on the signup page.
            lines.push("[System.Windows.Forms.SendKeys]::SendWait('{TAB}')".to_string());
            lines.push("Start-Sleep -Milliseconds 300".to_string());
        }
        lines.push(format!("Set-Clipboard -Value '{}'", ps_quote(&password)));
        lines.push("[System.Windows.Forms.SendKeys]::SendWait('^v')".to_string());
        lines.push("Start-Sleep -Milliseconds 300".to_string());
    }
    // 粘贴完成后清空剪贴板，避免密码长时间驻留。
    lines.push("Set-Clipboard -Value ''".to_string());
    lines.push("Write-Output 'OK'".to_string());

    let script = lines.join("\n");
    let encoded = encode_powershell_command(&script);
    let run = tokio::task::spawn_blocking(move || {
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-EncodedCommand",
                &encoded,
            ])
            .output()
    });
    let output = match tokio::time::timeout(Duration::from_secs(15), run).await {
        Ok(Ok(Ok(o))) => o,
        Ok(Ok(Err(e))) => return Err(format!("无法执行自动填表命令：{}", e)),
        Ok(Err(e)) => return Err(format!("自动填表任务异常：{}", e)),
        Err(_) => return Err("自动填表超时（15 秒），已取消。请改用“复制邮箱/复制密码”手动粘贴。".to_string()),
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("自动填表失败：{}", err.trim()));
    }
    Ok("已填入注册页，请检查后继续人工验证并提交。".to_string())
}

#[tauri::command]
fn list_accounts(app: AppHandle) -> Result<Vec<Account>, String> {
    let store = get_store(&app)?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    Ok(accounts)
}

#[tauri::command]
fn update_account_avatar(app: AppHandle, id: String, avatar: Option<String>) -> Result<(), String> {
    let store = get_store(&app)?;
    let mut accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let account = accounts
        .iter_mut()
        .find(|a| a.id == id)
        .ok_or("Account not found")?;
    account.avatar = avatar;
    store.set("accounts", serde_json::to_value(&accounts).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn count_zones(app: AppHandle, id: String) -> Result<i64, String> {
    let store = get_store(&app)?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let account = accounts
        .iter()
        .find(|a| a.id == id)
        .ok_or("Account not found")?;
    let secret = decrypt_token(&account.token_encrypted)?;
    let auth = CfAuth::from_account(account, secret);
    // per_page=1 只需拿 result_info.total_count，一次请求得到精确总数（自动含分页）
    let resp: CloudflareResponse<Vec<serde_json::Value>> =
        cf_get(&auth, "/zones?per_page=1").await?;
    if !resp.success {
        return Err(format!(
            "Cloudflare API error: {}",
            serde_json::to_string(&resp.errors).unwrap_or_default()
        ));
    }
    let total = resp
        .result_info
        .as_ref()
        .and_then(|i| i.get("total_count"))
        .and_then(|v| v.as_i64())
        .unwrap_or(resp.result.map(|r| r.len() as i64).unwrap_or(0));
    Ok(total)
}

#[tauri::command]
fn get_account_token(app: AppHandle, id: String) -> Result<String, String> {
    let store = get_store(&app)?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let account = accounts.iter().find(|a| a.id == id).ok_or("Account not found")?;
    decrypt_token(&account.token_encrypted)
}

/// 编辑态读取账户密钥与登录密码明文；列表等非编辑态不调用。
#[derive(Serialize)]
struct AccountSecrets {
    token: String,
    password: String,
}

#[tauri::command]
fn get_account_secrets(app: AppHandle, id: String) -> Result<AccountSecrets, String> {
    let store = get_store(&app)?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let account = accounts.iter().find(|a| a.id == id).ok_or("Account not found")?;
    Ok(AccountSecrets {
        token: decrypt_token(&account.token_encrypted)?,
        password: account
            .password_encrypted
            .as_ref()
            .and_then(|enc| decrypt_token(enc).ok())
            .unwrap_or_default(),
    })
}

#[tauri::command]
fn delete_account(app: AppHandle, id: String) -> Result<(), String> {
    let store = get_store(&app)?;
    let mut accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    accounts.retain(|a| a.id != id);
    store.set("accounts", serde_json::to_value(&accounts).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn set_current_account(
    state: State<AppState>,
    account: Account,
    _token: String,
) -> Result<(), String> {
    let mut current = state.current_account.lock().map_err(|e| e.to_string())?;
    *current = Some(account.clone());
    let mut id_state = state.current_account_id.lock().map_err(|e| e.to_string())?;
    *id_state = Some(account.id);
    Ok(())
}

#[tauri::command]
fn clear_current_account(state: State<AppState>) -> Result<(), String> {
    let mut current = state.current_account.lock().map_err(|e| e.to_string())?;
    *current = None;
    let mut id_state = state.current_account_id.lock().map_err(|e| e.to_string())?;
    *id_state = None;
    Ok(())
}

#[tauri::command]
fn get_current_account(state: State<AppState>) -> Result<Option<Account>, String> {
    let current = state.current_account.lock().map_err(|e| e.to_string())?;
    Ok(current.clone())
}

fn get_current_auth(state: &State<AppState>) -> Result<CfAuth, String> {
    let id = state
        .current_account_id
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or_else(|| "No account selected".to_string())?;
    let store = state.app.store("accounts.json").map_err(|e| e.to_string())?;
    let accounts: Vec<Account> = store
        .get("accounts")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let account = accounts
        .iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "Current account not found".to_string())?;
    let secret = decrypt_token(&account.token_encrypted)?;
    Ok(CfAuth::from_account(account, secret))
}

#[tauri::command]
async fn list_zones(state: State<'_, AppState>) -> Result<CloudflareResponse<Vec<serde_json::Value>>, String> {
    let auth = get_current_auth(&state)?;
    cf_get(&auth, "/zones").await
}

#[tauri::command]
async fn list_dns_records(
    state: State<'_, AppState>,
    zone_id: String,
) -> Result<CloudflareResponse<Vec<serde_json::Value>>, String> {
    let auth = get_current_auth(&state)?;
    cf_get(&auth, &format!("/zones/{}/dns_records", zone_id)).await
}

#[tauri::command]
async fn add_dns_record(
    state: State<'_, AppState>,
    zone_id: String,
    record: serde_json::Value,
) -> Result<CloudflareResponse<serde_json::Value>, String> {
    let auth = get_current_auth(&state)?;
    cf_post(&auth, &format!("/zones/{}/dns_records", zone_id), record).await
}

#[tauri::command]
async fn update_dns_record(
    state: State<'_, AppState>,
    zone_id: String,
    record_id: String,
    record: serde_json::Value,
) -> Result<CloudflareResponse<serde_json::Value>, String> {
    let auth = get_current_auth(&state)?;
    cf_patch(&auth, &format!("/zones/{}/dns_records/{}", zone_id, record_id), record).await
}

#[tauri::command]
async fn delete_dns_record(
    state: State<'_, AppState>,
    zone_id: String,
    record_id: String,
) -> Result<CloudflareResponse<serde_json::Value>, String> {
    let auth = get_current_auth(&state)?;
    cf_delete(&auth, &format!("/zones/{}/dns_records/{}", zone_id, record_id)).await
}

#[tauri::command]
async fn purge_cache(
    state: State<'_, AppState>,
    zone_id: String,
) -> Result<CloudflareResponse<serde_json::Value>, String> {
    let auth = get_current_auth(&state)?;
    cf_post(&auth, &format!("/zones/{}/purge_cache", zone_id), serde_json::json!({"purge_everything": true})).await
}

#[tauri::command]
fn minimize_window(app: AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("Main window not found")?;
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn maximize_window(app: AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("Main window not found")?;
    if window.is_maximized().map_err(|e| e.to_string())? {
        window.unmaximize().map_err(|e| e.to_string())
    } else {
        window.maximize().map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn close_window(app: AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("Main window not found")?;
    window.close().map_err(|e| e.to_string())
}

#[tauri::command]
fn show_main_window(app: AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("Main window not found")?;
    window.show().map_err(|e| e.to_string())?;
    window.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

/// 从最小化状态恢复主窗口并聚焦（自动填表用：粘贴后把应用带回前台）。
#[tauri::command]
fn restore_main_window(app: AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("Main window not found")?;
    window.unminimize().map_err(|e| e.to_string())?;
    window.show().map_err(|e| e.to_string())?;
    window.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

// ===== 内嵌注册助手（DOM 填充 + Turnstile 状态检测 + 自动提交）=====
// 借鉴浏览器扩展 content script 的做法，但在 Tauri WebviewWindow 内运行：
// 用原生 value setter + 事件派发填充表单（兼容 React/Vue），
// 只检测验证 token 是否生成，绝不破解人机验证；交互式验证仍需用户手动点击。
const SIGNUP_WINDOW_LABEL: &str = "cf-signup";
const SIGNUP_URL: &str = "https://dash.cloudflare.com/sign-up";

/// 记录内嵌注册窗口的页面加载情况，用于诊断"窗口空白"问题。
#[derive(Clone, Default, Serialize)]
struct SignupLoadState {
    url: String,
    last_event: String,
    error: String,
}

static SIGNUP_LOAD_STATE: OnceLock<Mutex<SignupLoadState>> = OnceLock::new();

fn signup_load_state() -> &'static Mutex<SignupLoadState> {
    SIGNUP_LOAD_STATE.get_or_init(|| Mutex::new(SignupLoadState::default()))
}

/// 打开/聚焦内嵌注册窗口。已存在则直接聚焦，不重复创建。
#[tauri::command]
fn open_signup_window(app: AppHandle) -> Result<String, String> {
    if let Some(win) = app.get_webview_window(SIGNUP_WINDOW_LABEL) {
        win.show().map_err(|e| e.to_string())?;
        win.set_focus().map_err(|e| e.to_string())?;
        let current = win.url().map(|u| u.to_string()).unwrap_or_default();
        // 再点一次"打开注册窗口"即可自愈空白页，无需额外按钮。
        if current == "about:blank" || current.is_empty() {
            win.navigate(SIGNUP_URL.parse::<tauri::Url>().map_err(|e| e.to_string())?)
                .map_err(|e| format!("重新加载注册页失败: {}", e))?;
            return Ok("注册窗口此前停在空白页，已重新加载注册页".to_string());
        }
        return Ok(format!("注册窗口已存在（当前地址：{}）", current));
    }
    let url = WebviewUrl::External(
        SIGNUP_URL
            .parse()
            .map_err(|e| format!("注册页 URL 无效: {}", e))?,
    );
    if let Ok(mut st) = signup_load_state().lock() {
        st.url = SIGNUP_URL.to_string();
        st.last_event = "创建窗口".to_string();
        st.error.clear();
    }
    let _win = WebviewWindowBuilder::new(&app, SIGNUP_WINDOW_LABEL, url)
        .title("Cloudflare 注册助手")
        .inner_size(1180.0, 820.0)
        .center()
        .resizable(true)
        .on_page_load(|_win, payload| {
            if let Ok(mut st) = signup_load_state().lock() {
                st.url = payload.url().to_string();
                st.last_event = format!("{:?}", payload.event());
            }
        })
        .build()
        .map_err(|e| format!("创建注册窗口失败: {}", e))?;
    Ok("已打开注册窗口，页面加载后可点“自动填充并验证”".to_string())
}

/// 等待注册页真正渲染出表单，避免页面尚未加载完成时注入导致"静默不生效"。
/// 返回 "READY"（邮箱+密码框都在）/ "EMAIL_ONLY"（仅邮箱框，密码可能在下一步）。
const SIGNUP_READY_JS: &str = r#"
(function () {
  var email = document.querySelector("input[type='email'], input[name='email'], input[name='username'], input[id='email'], input[autocomplete='email']");
  var pw = document.querySelector("input[type='password'], input[name='password'], input[id='password'], input[autocomplete='new-password']");
  if (email && pw) return "READY";
  if (email) return "EMAIL_ONLY";
  return "LOADING";
})()
"#;

/// 统一的 eval_with_callback 封装：结果回传放到 blocking 线程，不阻塞 Tauri UI 线程。
async fn eval_signup_js(win: WebviewWindow, js: String) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    win.eval_with_callback(js, move |result| {
        let _ = tx.send(result);
    })
    .map_err(|e| format!("注入脚本失败: {}", e))?;
    match tokio::time::timeout(
        Duration::from_secs(8),
        tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(8))),
    )
    .await
    {
        Ok(Ok(Ok(v))) => Ok(v),
        _ => Err("脚本结果回传超时。请确认注册页面已加载完成后重试。".to_string()),
    }
}

#[tauri::command]
async fn wait_for_signup_form(app: AppHandle) -> Result<String, String> {
    let win = app
        .get_webview_window(SIGNUP_WINDOW_LABEL)
        .ok_or_else(|| "注册窗口未打开，请先点“打开官网注册”".to_string())?;
    let mut last = "LOADING".to_string();
    let mut retries = 0;
    for _ in 0..60 {
        let current = win.url().map(|u| u.to_string()).unwrap_or_default();
        // WebView2 偶尔创建后停在 about:blank，主动重新导航，避免一直空白。
        if (current == "about:blank" || current.is_empty()) && retries < 2 {
            retries += 1;
            if let Ok(target) = SIGNUP_URL.parse::<tauri::Url>() {
                let _ = win.navigate(target);
            }
            sleep(Duration::from_millis(800)).await;
            continue;
        }
        if let Ok(v) = eval_signup_js(win.clone(), SIGNUP_READY_JS.to_string()).await {
            last = v.trim_matches('"').to_string();
            if last == "READY" || last == "EMAIL_ONLY" {
                return Ok(last);
            }
        }
        // 页面导航期间 ExecuteScript 会失败，重试即可，不把瞬时错误抛给前端。
        sleep(Duration::from_millis(500)).await;
    }
    let current = win.url().map(|u| u.to_string()).unwrap_or_default();
    let st_last = signup_load_state()
        .lock()
        .map(|s| s.last_event.clone())
        .unwrap_or_default();
    Err(format!(
        "注册页表单未在 30 秒内加载完成（状态：{}，当前地址：{}，加载事件：{}）。可点“打开注册窗口”重试，或检查网络。",
        last, current, st_last
    ))
}

/// 查询注册窗口的真实地址和加载事件，供前端诊断空白页。
#[tauri::command]
async fn get_signup_window_status(app: AppHandle) -> Result<serde_json::Value, String> {
    let win = app.get_webview_window(SIGNUP_WINDOW_LABEL);
    let current_url = win
        .as_ref()
        .and_then(|w| w.url().ok())
        .map(|u| u.to_string())
        .unwrap_or_default();
    let st = signup_load_state().lock().map_err(|e| e.to_string())?.clone();
    let ready = match &win {
        Some(w) => eval_signup_js(w.clone(), SIGNUP_READY_JS.to_string())
            .await
            .unwrap_or_default()
            .trim_matches('"')
            .to_string(),
        None => "NO_WINDOW".to_string(),
    };
    Ok(serde_json::json!({
        "exists": win.is_some(),
        "url": current_url,
        "ready": ready,
        "last_event": st.last_event,
        "error": st.error,
    }))
}

/// 手动重新导航到注册页（窗口空白时的重试入口）。
#[tauri::command]
async fn retry_signup_window(app: AppHandle) -> Result<String, String> {
    let win = app
        .get_webview_window(SIGNUP_WINDOW_LABEL)
        .ok_or_else(|| "注册窗口未打开，请先点“打开官网注册”".to_string())?;
    win.navigate(SIGNUP_URL.parse::<tauri::Url>().map_err(|e| e.to_string())?)
        .map_err(|e| format!("重新加载注册页失败: {}", e))?;
    if let Ok(mut st) = signup_load_state().lock() {
        st.error.clear();
        st.last_event = "手动重新加载".to_string();
    }
    Ok("已重新加载注册页".to_string())
}

/// 检测验证是否已通过（token 字段有值）。返回 "SOLVED" / "PENDING" / "NO_CAPTCHA"。
const SIGNUP_CHECK_JS: &str = r#"
(function () {
  var token = document.querySelector(
    "input[name='cf-turnstile-response'], input[name='cf-captcha-response'], input[name='turnstile-response'], textarea[name='cf-turnstile-response']"
  );
  if (token && token.value && token.value.length > 0) return "SOLVED";
  var g = document.querySelector("textarea[name='g-recaptcha-response']");
  if (g && g.value && g.value.length > 0) return "SOLVED";
  var cap = document.querySelector(".cf-turnstile, .g-recaptcha, .h-captcha, iframe[src*='challenges.cloudflare.com'], iframe[src*='turnstile']");
  return cap ? "PENDING" : "NO_CAPTCHA";
})()
"#;

/// 填充注册表单（不提交）。返回填充结果 JSON 字符串。
/// 参数用 serde_json 序列化为 JS 字面量，避免注入/转义问题。
fn build_signup_fill_js(email: &str, password: &str) -> String {
    let email_js = serde_json::to_string(email).unwrap_or_else(|_| "\"\"".to_string());
    let pw_js = serde_json::to_string(password).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"
(function () {{
  var EMAIL = {email};
  var PASSWORD = {pw};
  function setInputValue(el, value) {{
    var proto = el.tagName === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
    var setter = Object.getOwnPropertyDescriptor(proto, 'value');
    if (setter && setter.set) setter.set.call(el, value); else el.value = value;
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    el.dispatchEvent(new Event('blur', {{ bubbles: true }}));
    el.dispatchEvent(new KeyboardEvent('keydown', {{ bubbles: true }}));
    el.dispatchEvent(new KeyboardEvent('keyup', {{ bubbles: true }}));
  }}
  function findInput(selectors) {{
    for (var i = 0; i < selectors.length; i++) {{
      var el = document.querySelector(selectors[i]);
      if (el) return el;
    }}
    return null;
  }}
  var emailSelectors = [
    "input[type='email']", "input[name='email']", "input[name='username']",
    "input[id='email']", "input[placeholder*='邮箱']", "input[placeholder*='email']",
    "input[autocomplete='email']"
  ];
  var pwSelectors = [
    "input[type='password']", "input[name='password']", "input[id='password']",
    "input[placeholder*='密码']", "input[placeholder*='password']",
    "input[autocomplete='new-password']"
  ];
  var emailInput = findInput(emailSelectors);
  var pwInput = findInput(pwSelectors);
  if (emailInput) setInputValue(emailInput, EMAIL);
  if (pwInput) setInputValue(pwInput, PASSWORD);
  // Only tick agreement/terms checkboxes. Never touch captcha or "remember me" options.
  var checked = 0;
  document.querySelectorAll("input[type='checkbox']").forEach(function (cb) {{
    if (cb.checked || cb.closest('.cf-turnstile, .g-recaptcha, .h-captcha')) return;
    var label = cb.closest('label');
    var text = ((label ? label.textContent : (cb.parentElement ? cb.parentElement.textContent : '')) || '').trim();
    if (/agree|accept|terms|service|privacy|policy|协议|条款|同意/i.test(text)) {{
      cb.checked = true;
      cb.dispatchEvent(new Event('change', {{ bubbles: true }}));
      checked++;
    }}
  }});
  return JSON.stringify({{
    email: !!emailInput, password: !!pwInput, checked: checked, url: location.href
  }});
}})()
"#,
        email = email_js,
        pw = pw_js,
    )
}

/// 在注册窗口填充表单。返回填充结果（前端据此提示）。
#[tauri::command]
async fn fill_signup_window(app: AppHandle, email: String, password: String) -> Result<String, String> {
    let win = app
        .get_webview_window(SIGNUP_WINDOW_LABEL)
        .ok_or_else(|| "注册窗口未打开，请先点“打开官网注册”".to_string())?;
    let js = build_signup_fill_js(&email, &password);
    eval_signup_js(win, js).await
}

/// 检测注册页验证状态：SOLVED（token 已生成）/ PENDING（需人工点验证）/ NO_CAPTCHA（无验证组件）。
#[tauri::command]
async fn check_signup_captcha(app: AppHandle) -> Result<String, String> {
    let win = app
        .get_webview_window(SIGNUP_WINDOW_LABEL)
        .ok_or_else(|| "注册窗口未打开".to_string())?;
    let v = eval_signup_js(win, SIGNUP_CHECK_JS.to_string()).await?;
    Ok(v.trim_matches('"').to_string())
}

/// 验证通过后自动点击注册/提交按钮（不破解验证，仅在 token 已生成时调用）。
#[tauri::command]
async fn submit_signup_form(app: AppHandle) -> Result<String, String> {
    let win = app
        .get_webview_window(SIGNUP_WINDOW_LABEL)
        .ok_or_else(|| "注册窗口未打开".to_string())?;
    let js = r#"
(function () {
  // Exclude "Continue with Google/Apple/GitHub": clicking those starts social login.
  var social = /with\s*(google|apple|github)|google|apple|github/i;
  var action = /创\s*建|注\s*册|sign\s*up|create\s*account|continue|继续/i;
  var btns = Array.from(document.querySelectorAll("button, input[type='submit']"));
  var candidates = btns.filter(function (b) {
    var t = (b.textContent || b.value || "").trim();
    return t && action.test(t) && !social.test(t);
  });
  // Social buttons usually appear above the email form, so prefer the last match.
  var btn = candidates[candidates.length - 1]
    || document.querySelector("button[type='submit'], input[type='submit']");
  if (!btn) return "NO_BUTTON";
  if (btn.disabled) return "BUTTON_DISABLED";
  btn.click();
  return "CLICKED";
})()
"#;
    let v = eval_signup_js(win, js.to_string()).await?;
    Ok(v.trim_matches('"').to_string())
}

// ===== 真实浏览器控制（CDP）：替代内嵌 WebView2 窗口 =====
// 内嵌 WebView2 在部分环境会白屏/卡死。改为启动一个带调试端口的独立
// Edge/Chrome 实例，前端通过 WebSocket + Runtime.evaluate 直接操作真实页面，
// 页面渲染完全交给浏览器，不依赖 Tauri 窗口。
const CDP_PORT: u16 = 9333;

/// 启动带调试端口的独立浏览器实例并打开注册页。
/// 使用独立 user-data-dir，不干扰用户日常浏览器配置。
#[tauri::command]
async fn launch_browser_assistant(app: AppHandle) -> Result<String, String> {
    let profile = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法获取应用数据目录: {}", e))?
        .join("browser-assistant");
    let dir = profile.to_string_lossy().replace('\'', "''");
    let ps = format!(
        r#"
$ErrorActionPreference = 'Stop'
$dir = '{dir}'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$pf86 = ${{env:ProgramFiles(x86)}}
$pf = $env:ProgramFiles
$la = $env:LOCALAPPDATA
$paths = @(
  "$pf86\Microsoft\Edge\Application\msedge.exe",
  "$pf\Microsoft\Edge\Application\msedge.exe",
  "$la\Microsoft\Edge\Application\msedge.exe",
  "$pf\Google\Chrome\Application\chrome.exe",
  "$pf86\Google\Chrome\Application\chrome.exe",
  "$la\Google\Chrome\Application\chrome.exe"
)
$exe = $paths | Where-Object {{ Test-Path $_ }} | Select-Object -First 1
if (-not $exe) {{ throw 'NO_BROWSER' }}
Start-Process -FilePath $exe -ArgumentList @(
  '--remote-debugging-port={port}',
  '--remote-allow-origins=*',
  "--user-data-dir=$dir",
  '--no-first-run',
  '--no-default-browser-check',
  '--new-window',
  'https://dash.cloudflare.com/sign-up'
)
'OK: ' + $exe
"#,
        dir = dir,
        port = CDP_PORT,
    );
    let encoded = encode_powershell_command(&ps);
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .output()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("启动浏览器失败: {}", e))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).to_string();
        if err.contains("NO_BROWSER") {
            return Err("未找到 Edge 或 Chrome 浏览器，请先安装其一。".to_string());
        }
        return Err(format!("启动浏览器失败: {}", err));
    }
    // 等待调试端口就绪（首次启动可能需要几秒）
    for _ in 0..40 {
        if let Ok(resp) = reqwest::get(format!("http://127.0.0.1:{}/json/version", CDP_PORT)).await {
            if resp.status().is_success() {
                return Ok("已启动注册浏览器，正在打开 Cloudflare 注册页".to_string());
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
    Err("浏览器已启动，但控制通道未在 20 秒内就绪，请重试。".to_string())
}

/// 代理 CDP 标签列表，避开前端跨域限制。
#[tauri::command]
async fn browser_get_targets() -> Result<serde_json::Value, String> {
    let url = format!("http://127.0.0.1:{}/json/list", CDP_PORT);
    let resp = reqwest::get(&url)
        .await
        .map_err(|e| format!("无法连接浏览器控制通道: {}", e))?;
    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cloudflare_request(
    state: State<'_, AppState>,
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<CloudflareResponse<serde_json::Value>, String> {
    let auth = get_current_auth(&state)?;
    match method.to_uppercase().as_str() {
        "GET" => cf_get(&auth, &path).await,
        "POST" => cf_post(&auth, &path, body.unwrap_or(serde_json::json!({}))).await,
        "PUT" => cf_put(&auth, &path, body.unwrap_or(serde_json::json!({}))).await,
        "PATCH" => cf_patch(&auth, &path, body.unwrap_or(serde_json::json!({}))).await,
        "DELETE" => cf_delete(&auth, &path).await,
        _ => Err(format!("Unsupported HTTP method: {}", method)),
    }
}

#[tauri::command]
async fn cloudflare_request_text(
    state: State<'_, AppState>,
    method: String,
    path: String,
    body: Option<serde_json::Value>,
    content_type: Option<String>,
) -> Result<String, String> {
    let auth = get_current_auth(&state)?;
    let client = http_client();
    let url = format!("https://api.cloudflare.com/client/v4{}", path);

    let method_upper = method.to_uppercase();
    let method_str = method_upper.as_str();
    if !matches!(method_str, "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return Err(format!("Unsupported HTTP method: {}", method));
    }

    let content_type_clone = content_type.clone();
    let body_clone = body.clone();
    let auth_clone = auth.clone();
    let res = send_with_retry(|| {
        let mut req = match method_str {
            "GET" => client.get(&url),
            "POST" => client.post(&url),
            "PUT" => client.put(&url),
            "PATCH" => client.patch(&url),
            "DELETE" => client.delete(&url),
            _ => unreachable!(),
        };
        req = apply_auth(req, &auth_clone).timeout(Duration::from_secs(120));
        if let Some(ref ct) = content_type_clone {
            req = req.header("Content-Type", ct.clone());
        }
        if let Some(ref b) = body_clone {
            let is_json = content_type_clone.as_deref() == Some("application/json");
            if is_json {
                req = req.json(b);
            } else {
                let body_text = match b {
                    serde_json::Value::String(s) => s.clone(),
                    _ => b.to_string(),
                };
                req = req.body(body_text);
            }
        }
        req
    })
    .await?;

    let status = res.status();
    let text = res.text().await.map_err(|e| e.to_string())?;

    if !status.is_success() {
        return Err(format_cf_error(status, &text, &auth));
    }

    Ok(text)
}

/// 为 wrangler 子进程注入凭据环境变量。
/// - API Token：`CLOUDFLARE_API_TOKEN`
/// - Global API Key：`CLOUDFLARE_API_KEY` + `CLOUDFLARE_EMAIL`
fn apply_wrangler_env(cmd: &mut tokio::process::Command, auth: &CfAuth) {
    cmd.env("NO_COLOR", "1");
    match auth.auth_type {
        AuthType::Token => {
            cmd.env("CLOUDFLARE_API_TOKEN", &auth.secret);
            cmd.env_remove("CLOUDFLARE_API_KEY");
            cmd.env_remove("CLOUDFLARE_EMAIL");
        }
        AuthType::GlobalKey => {
            cmd.env("CLOUDFLARE_API_KEY", &auth.secret);
            cmd.env("CLOUDFLARE_EMAIL", &auth.email);
            cmd.env_remove("CLOUDFLARE_API_TOKEN");
        }
    }
}

#[tauri::command]
async fn deploy_pages_local(
    state: State<'_, AppState>,
    project_name: String,
    directory: String,
    branch: String,
    environment: String,
    env_vars: Vec<PagesEnvVar>,
) -> Result<String, String> {
    let auth = get_current_auth(&state)?;
    let account = state
        .current_account
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("未选择账户")?;
    let account_id = account.account_id.ok_or("当前账户缺少 Account ID")?;

    // 1. 通过项目更新接口设置环境变量（支持 plain_text / secret_text）
    if !env_vars.is_empty() {
        let mut env_vars_map = serde_json::Map::new();
        for v in env_vars {
            let entry = serde_json::json!({
                "type": if v.is_secret { "secret_text" } else { "plain_text" },
                "value": v.value
            });
            env_vars_map.insert(v.name, entry);
        }
        let patch_body = serde_json::json!({
            "deployment_configs": {
                environment: {
                    "env_vars": env_vars_map
                }
            }
        });
        let path = format!("/accounts/{}/pages/projects/{}", account_id, project_name);
        cf_patch::<serde_json::Value>(&auth, &path, patch_body).await.map_err(|e| {
            format!("设置 Pages 环境变量失败：{}", e)
        })?;
    }

    // 2. 调用 wrangler pages deploy 上传本地目录
    let mut cmd = tokio::process::Command::new("cmd");
    cmd.args(&[
        "/C",
        "npx",
        "--yes",
        "wrangler",
        "pages",
        "deploy",
        &directory,
        "--project-name",
        &project_name,
        "--branch",
        &branch,
        "--commit-dirty=true",
    ])
    .env("CLOUDFLARE_ACCOUNT_ID", &account_id);
    apply_wrangler_env(&mut cmd, &auth);

    let output = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("启动 wrangler 失败（请确认已安装 Node.js）：{}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!("Pages 部署失败：\n{}\n{}", stdout, stderr));
    }
    Ok(format!("{}\n{}", stdout, stderr))
}

async fn cf_put<T: serde::de::DeserializeOwned>(
    auth: &CfAuth,
    path: &str,
    body: serde_json::Value,
) -> Result<CloudflareResponse<T>, String> {
    cf_send(auth, "PUT", path, Some(body)).await
}

// ============================================================================
// Pages Direct Upload (zip) — 借鉴 orange-cloud Android PagesRepository
// ============================================================================

#[derive(Serialize, Deserialize, Debug, Clone)]
struct PagesDeployFileRust {
    path: String,
    data: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct PagesAssetMetadataRust {
    #[serde(rename = "contentType")]
    content_type: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct PagesAssetUploadRust {
    key: String,
    value: String,
    metadata: PagesAssetMetadataRust,
    base64: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct PagesHashesBodyRust {
    hashes: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct PagesUploadTokenRust {
    jwt: String,
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn compute_pages_hash(path: &str, data: &[u8]) -> String {
    let b64 = BASE64.encode(data);
    let ext = path.rsplitn(2, '.').next().unwrap_or("");
    let input = format!("{}{}", b64, ext);
    let hash = blake3::hash(input.as_bytes());
    // 取 hex 前 32 位（16 字节）
    to_hex(&hash.as_bytes()[..16])
}

fn content_type_from_path(path: &str) -> &'static str {
    match path.rsplitn(2, '.').next().unwrap_or("") {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn normalize_pages_paths(files: Vec<(String, Vec<u8>)>) -> Vec<PagesDeployFileRust> {
    let cleaned: Vec<(String, Vec<u8>)> = files
        .into_iter()
        .map(|(n, b)| (n.replace('\\', "/").trim_start_matches('/').to_string(), b))
        .filter(|(n, _)| !n.is_empty())
        .collect();

    if cleaned.is_empty() {
        return Vec::new();
    }

    let first_segs: std::collections::HashSet<String> = cleaned
        .iter()
        .map(|(n, _)| n.split('/').next().unwrap_or("").to_string())
        .collect();

    let strip = if first_segs.len() == 1 && cleaned.iter().all(|(n, _)| n.contains('/')) {
        match first_segs.iter().next() {
            Some(top) => format!("{}/", top),
            None => String::new(),
        }
    } else {
        String::new()
    };

    cleaned
        .into_iter()
        .map(|(n, b)| {
            let rel = n.strip_prefix(&strip).unwrap_or(&n).to_string();
            (rel, b)
        })
        .filter(|(rel, _)| !rel.is_empty() && !rel.ends_with('/'))
        .map(|(rel, b)| PagesDeployFileRust {
            path: format!("/{}", rel),
            data: b,
        })
        .collect()
}

fn read_zip_file(path: &str) -> Result<Vec<PagesDeployFileRust>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(|e| e.to_string())?;
        entries.push((name, data));
    }
    Ok(normalize_pages_paths(entries))
}

async fn cf_pages_assets_request<T: serde::de::DeserializeOwned>(
    jwt: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<T, String> {
    let client = http_client();
    let url = format!("https://api.cloudflare.com/client/v4/{}", path);
    let method_upper = method.to_uppercase();
    let method_str = method_upper.as_str();

    let body_clone = body.clone();
    let res = send_with_retry(|| {
        let mut req = match method_str {
            "GET" => client.get(&url),
            "POST" => client.post(&url),
            "PUT" => client.put(&url),
            "PATCH" => client.patch(&url),
            "DELETE" => client.delete(&url),
            _ => unreachable!(),
        };
        req = req
            .header("Authorization", format!("Bearer {}", jwt))
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(120));
        if let Some(ref b) = body_clone {
            req = req.json(b);
        }
        req
    })
    .await?;

    let status = res.status();
    let text = res.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status, text));
    }
    let envelope: CloudflareResponse<T> = serde_json::from_str(&text)
        .map_err(|e| format!("JSON parse error: {} | response: {}", e, text))?;
    if !envelope.success {
        return Err(format!("Cloudflare API error: {:?}", envelope.errors));
    }
    envelope.result.ok_or_else(|| "Empty result".to_string())
}

async fn upload_pages_batch(jwt: &str, payloads: Vec<PagesAssetUploadRust>) -> Result<(), String> {
    let body = serde_json::to_value(&payloads).map_err(|e| e.to_string())?;
    cf_pages_assets_request::<serde_json::Value>(jwt, "POST", "pages/assets/upload", Some(body)).await?;
    Ok(())
}

async fn check_missing_hashes(jwt: &str, hashes: Vec<String>) -> Result<Vec<String>, String> {
    let body = serde_json::to_value(&PagesHashesBodyRust { hashes })
        .map_err(|e| e.to_string())?;
    cf_pages_assets_request::<Vec<String>>(jwt, "POST", "pages/assets/check-missing", Some(body)).await
}

async fn upsert_hashes(jwt: &str, hashes: Vec<String>) -> Result<(), String> {
    let body = serde_json::to_value(&PagesHashesBodyRust { hashes })
        .map_err(|e| e.to_string())?;
    cf_pages_assets_request::<serde_json::Value>(jwt, "POST", "pages/assets/upsert-hashes", Some(body)).await?;
    Ok(())
}

async fn create_pages_deployment(
    auth: &CfAuth,
    account_id: &str,
    project_name: &str,
    manifest: HashMap<String, String>,
) -> Result<serde_json::Value, String> {
    let client = http_client();
    let url = format!(
        "https://api.cloudflare.com/client/v4/accounts/{}/pages/projects/{}/deployments",
        account_id, project_name
    );

    let manifest_json = serde_json::to_string(&manifest).map_err(|e| e.to_string())?;
    let auth_clone = auth.clone();

    let res = send_with_retry(|| {
        let form = reqwest::multipart::Form::new().text("manifest", manifest_json.clone());
        apply_auth(client.post(&url), &auth_clone)
            .multipart(form)
            .timeout(Duration::from_secs(120))
    })
    .await?;

    let status = res.status();
    let text = res.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format_cf_error(status, &text, auth));
    }
    let envelope: CloudflareResponse<serde_json::Value> = serde_json::from_str(&text)
        .map_err(|e| format!("JSON parse error: {} | response: {}", e, text))?;
    if !envelope.success {
        return Err(format!("Cloudflare API error: {:?}", envelope.errors));
    }
    envelope.result.ok_or_else(|| "Empty result".to_string())
}

#[tauri::command]
async fn deploy_pages_zip(
    state: State<'_, AppState>,
    project_name: String,
    zip_path: String,
) -> Result<serde_json::Value, String> {
    let auth = get_current_auth(&state)?;
    let account = state
        .current_account
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("未选择账户")?;
    let account_id = account.account_id.ok_or("当前账户缺少 Account ID")?;

    let files = read_zip_file(&zip_path)?;
    if files.is_empty() {
        return Err("压缩包为空或没有可部署文件".to_string());
    }

    // 计算 manifest 和按 hash 索引的文件
    let mut manifest = HashMap::<String, String>::new();
    let mut file_by_hash = HashMap::<String, PagesDeployFileRust>::new();
    let mut b64_by_hash = HashMap::<String, String>::new();
    for f in files {
        let ext = f.path.rsplitn(2, '.').next().unwrap_or("").to_string();
        let b64 = BASE64.encode(&f.data);
        let hash = compute_pages_hash(&f.path, &f.data);
        manifest.insert(f.path.clone(), hash.clone());
        file_by_hash.insert(hash.clone(), f);
        b64_by_hash.insert(hash, b64 + &ext);
    }

    // 1. 获取上传 JWT
    let upload_token: PagesUploadTokenRust =
        cf_get::<PagesUploadTokenRust>(&auth, &format!("/accounts/{}/pages/projects/{}/upload-token", account_id, project_name))
            .await
            .map_err(|e| format!("获取上传令牌失败: {}", e))?
            .result
            .ok_or("上传令牌为空")?;
    let jwt = upload_token.jwt;

    // 2. 检查缺失 hash
    let all_hashes: Vec<String> = manifest.values().cloned().collect();
    let missing = check_missing_hashes(&jwt, all_hashes.clone()).await
        .map_err(|e| format!("check-missing 失败: {}", e))?;

    // 3. 分批上传缺失文件
    if !missing.is_empty() {
        let mut uploads = Vec::new();
        for h in &missing {
            if let Some(f) = file_by_hash.get(h) {
                let b64 = BASE64.encode(&f.data);
                uploads.push((h.clone(), f.clone(), b64));
            }
        }

        let max_bytes = 8 * 1024 * 1024;
        let max_count = 50;
        let mut batches: Vec<Vec<(String, PagesDeployFileRust, String)>> = Vec::new();
        let mut current: Vec<(String, PagesDeployFileRust, String)> = Vec::new();
        let mut current_bytes: usize = 0;

        for item in uploads {
            let size = item.1.data.len();
            if !current.is_empty() && (current_bytes + size > max_bytes || current.len() >= max_count) {
                batches.push(current);
                current = Vec::new();
                current_bytes = 0;
            }
            current_bytes += size;
            current.push(item);
        }
        if !current.is_empty() {
            batches.push(current);
        }

        for batch in batches {
            let payloads: Vec<PagesAssetUploadRust> = batch
                .into_iter()
                .map(|(h, f, b64)| PagesAssetUploadRust {
                    key: h,
                    value: b64,
                    metadata: PagesAssetMetadataRust {
                        content_type: content_type_from_path(&f.path).to_string(),
                    },
                    base64: true,
                })
                .collect();
            upload_pages_batch(&jwt, payloads).await
                .map_err(|e| format!("上传文件批次失败: {}", e))?;
        }
    }

    // 4. upsert hashes
    upsert_hashes(&jwt, all_hashes).await
        .map_err(|e| format!("upsert-hashes 失败: {}", e))?;

    // 5. 创建部署
    create_pages_deployment(&auth, &account_id, &project_name, manifest).await
        .map_err(|e| format!("创建部署失败: {}", e))
}


// ============================================================================
// Wrangler CLI 部署（在项目目录执行 wrangler pages deploy / deploy 等）
// ============================================================================

#[tauri::command]
async fn deploy_pages_wrangler(
    state: State<'_, AppState>,
    project_dir: String,
    cmd: String,
    out_dir: Option<String>,
    extra_args: Option<String>,
) -> Result<String, String> {
    let auth = get_current_auth(&state)?;
    let account = state
        .current_account
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("未选择账户")?;
    let account_id = account.account_id.ok_or("当前账户缺少 Account ID")?;

    let project_path = std::path::PathBuf::from(&project_dir);
    if !project_path.exists() || !project_path.is_dir() {
        return Err(format!("项目目录不存在: {}", project_dir));
    }

    // 解析命令，例如 "pages deploy" -> ["pages", "deploy"]
    let mut args: Vec<String> = cmd.split_whitespace().map(|s| s.to_string()).collect();
    if args.is_empty() {
        return Err("Wrangler 命令不能为空".to_string());
    }

    let is_pages = args.first().map(|s| s == "pages").unwrap_or(false);

    // 在最前面插入 wrangler
    let mut wrangler_args = vec!["wrangler".to_string()];
    wrangler_args.append(&mut args);

    // Pages 项目：wrangler pages deploy [目录]
    // 优先级：1) wrangler.toml 里有 pages_build_output_dir → 不带位置参数，wrangler 自己读配置
    //        2) 用户手填输出目录 → 作为位置参数传入
    //        3) 自动探测常见输出目录
    if is_pages && !has_pages_build_output_dir(&project_path) {
        let out_dir = out_dir
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| detect_pages_out_dir(&project_path));
        match out_dir {
            Some(dir) => {
                let full = project_path.join(&dir);
                if !full.exists() || !full.is_dir() {
                    return Err(format!(
                        "构建输出目录不存在: {}\n请在「构建输出目录」里填写正确路径（如 dist、build、out），或在 wrangler.toml 里配置 pages_build_output_dir。",
                        dir
                    ));
                }
                // 位置参数必须紧跟在 `pages deploy` 之后
                wrangler_args.insert(3, dir);
            }
            None => {
                return Err(
                    "未找到构建输出目录。请二选一：\n1. 在「构建输出目录」里填写（如 dist、build、out）\n2. 在 wrangler.toml 里配置 pages_build_output_dir（推荐，Pages 一体部署项目都这么写）".to_string(),
                );
            }
        }
    }

    // 追加额外参数
    if let Some(extra) = extra_args {
        if !extra.trim().is_empty() {
            for arg in extra.split_whitespace() {
                wrangler_args.push(arg.to_string());
            }
        }
    }

    // 只有 Worker 项目才需要 compatibility-date；Pages 部署不需要
    if !is_pages {
        wrangler_args.push("--compatibility-date".to_string());
        wrangler_args.push("2026-08-28".to_string());
    }

    let mut wrangler_cmd = tokio::process::Command::new("cmd");
    wrangler_cmd
        .args(&["/C", "npx", "--yes"])
        .args(&wrangler_args)
        .current_dir(&project_path)
        .env("CLOUDFLARE_ACCOUNT_ID", &account_id);
    apply_wrangler_env(&mut wrangler_cmd, &auth);

    let output = wrangler_cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("启动 wrangler 失败（请确认已安装 Node.js）: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!("Wrangler 部署失败：\n{}\n{}", stdout, stderr));
    }
    Ok(format!("{}\n{}", stdout, stderr))
}

/// 检测 wrangler.toml / wrangler.json 是否配置了 pages_build_output_dir。
/// 配置了的话 wrangler pages deploy 无需位置参数，直接读配置。
fn has_pages_build_output_dir(project_path: &std::path::Path) -> bool {
    let toml_path = project_path.join("wrangler.toml");
    if toml_path.is_file() {
        if let Ok(content) = std::fs::read_to_string(&toml_path) {
            if content.contains("pages_build_output_dir") {
                return true;
            }
        }
    }
    let json_path = project_path.join("wrangler.json");
    if json_path.is_file() {
        if let Ok(content) = std::fs::read_to_string(&json_path) {
            if content.contains("pages_build_output_dir") {
                return true;
            }
        }
    }
    false
}

/// 在项目目录下自动探测常见的 Pages 构建输出目录
fn detect_pages_out_dir(project_path: &std::path::Path) -> Option<String> {
    for candidate in ["dist", "build", "out", "public", ".output/public", ".next", "www"] {
        let p = project_path.join(candidate);
        if p.is_dir() {
            // 有 index.html 的目录优先
            if p.join("index.html").exists() {
                return Some(candidate.to_string());
            }
        }
    }
    // 退一步：只要有目录就返回第一个存在的
    for candidate in ["dist", "build", "out", "public", ".output/public"] {
        if project_path.join(candidate).is_dir() {
            return Some(candidate.to_string());
        }
    }
    None
}
