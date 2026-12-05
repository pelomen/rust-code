use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const ISSUER: &str = "https://auth.openai.com";
pub const CALLBACK_PORT: u16 = 1455;
pub const CALLBACK_FALLBACK_PORT: u16 = 1457;
pub const CALLBACK_BIND_ATTEMPTS: u32 = 10;
pub const CALLBACK_BIND_RETRY_DELAY_MS: u64 = 200;
pub const POLLING_SAFETY_MARGIN_MS: u64 = 3000;
pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const BROWSER_METHOD_ID: &str = "chatgpt-browser";
pub const HEADLESS_METHOD_ID: &str = "chatgpt-headless";
pub const USER_AGENT: &str = "opencode/2.3.0-rs";

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

/// Same alphabet and construction as generatePKCE() in
/// packages/core/src/plugin/provider/openai.ts.
pub fn generate_pkce() -> Pkce {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut bytes = [0u8; 43];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    let verifier: String = bytes.iter().map(|b| CHARS[(*b % CHARS.len() as u8) as usize] as char).collect();
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    Pkce {
        challenge: URL_SAFE_NO_PAD.encode(digest),
        verifier,
    }
}

pub fn random_state() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn base64url_decode(input: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(input).map_err(|e| anyhow!("invalid base64url: {e}"))
}

pub fn authorize_url(redirect: &str, challenge: &str, state: &str) -> String {
    let params = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", redirect)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", state)
        .append_pair("originator", "opencode")
        .finish();
    format!("{ISSUER}/oauth/authorize?{params}")
}

#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    #[serde(default)]
    pub id_token: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct DeviceAuth {
    pub device_auth_id: String,
    pub user_code: String,
    /// Seconds, as a string, per the OpenAI device auth API.
    pub interval: String,
}

#[derive(Debug, Deserialize)]
pub struct DeviceToken {
    pub authorization_code: String,
    pub code_verifier: String,
}

async fn token_request(client: &reqwest::Client, form: Vec<(&str, String)>) -> Result<TokenResponse> {
    let response = client
        .post(format!("{ISSUER}/oauth/token"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", USER_AGENT)
        .form(&form)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("Request failed: {}", status.as_u16()));
    }
    Ok(response.json::<TokenResponse>().await?)
}

pub async fn exchange_code(client: &reqwest::Client, code: &str, redirect: &str, verifier: &str) -> Result<TokenResponse> {
    token_request(
        client,
        vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect.to_string()),
            ("client_id", CLIENT_ID.to_string()),
            ("code_verifier", verifier.to_string()),
        ],
    )
    .await
}

pub async fn refresh_token(client: &reqwest::Client, refresh: &str) -> Result<TokenResponse> {
    token_request(
        client,
        vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh.to_string()),
            ("client_id", CLIENT_ID.to_string()),
        ],
    )
    .await
}

pub async fn device_usercode(client: &reqwest::Client) -> Result<DeviceAuth> {
    let response = client
        .post(format!("{ISSUER}/api/accounts/deviceauth/usercode"))
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .json(&json!({ "client_id": CLIENT_ID }))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("Request failed: {}", status.as_u16()));
    }
    Ok(response.json::<DeviceAuth>().await?)
}

pub enum DevicePoll {
    Pending,
    Ready(DeviceToken),
    Failed(String),
}

pub async fn device_token(client: &reqwest::Client, device_auth_id: &str, user_code: &str) -> Result<DevicePoll> {
    let response = client
        .post(format!("{ISSUER}/api/accounts/deviceauth/token"))
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .json(&json!({ "device_auth_id": device_auth_id, "user_code": user_code }))
        .send()
        .await?;
    let status = response.status();
    if status.is_success() {
        return Ok(DevicePoll::Ready(response.json::<DeviceToken>().await?));
    }
    if status.as_u16() == 403 || status.as_u16() == 404 {
        return Ok(DevicePoll::Pending);
    }
    Ok(DevicePoll::Failed(format!("Device authorization failed: {}", status.as_u16())))
}

/// Builds the Credential.OAuth value exactly like credential() in the OpenAI plugin.
pub fn credential_value(method_id: &str, tokens: &TokenResponse) -> Value {
    let expires = crate::now_ms() + ((tokens.expires_in.unwrap_or(3600) * 1000) as f64);
    let mut value = json!({
        "type": "oauth",
        "methodID": method_id,
        "refresh": tokens.refresh_token,
        "access": tokens.access_token,
        "expires": expires,
    });
    if let Some(account_id) = extract_account_id(tokens) {
        value["metadata"] = json!({ "accountID": account_id });
    }
    value
}

/// id_token first, then access_token; inside the JWT claims:
/// chatgpt_account_id ?? ["https://api.openai.com/auth"].chatgpt_account_id ?? organizations[0].id
pub fn extract_account_id(tokens: &TokenResponse) -> Option<String> {
    tokens
        .id_token
        .as_deref()
        .and_then(jwt_account_id)
        .or_else(|| jwt_account_id(&tokens.access_token))
}

pub fn jwt_account_id(token: &str) -> Option<String> {
    let part = token.split('.').nth(1)?;
    let json_bytes = base64url_decode(part).ok()?;
    let claims: Value = serde_json::from_slice(&json_bytes).ok()?;
    claims
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth.get("chatgpt_account_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            claims
                .get("organizations")
                .and_then(Value::as_array)
                .and_then(|orgs| orgs.first())
                .and_then(|org| org.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jwt(claims: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(b"{}");
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("{header}.{body}.sig")
    }

    #[test]
    fn pkce_matches_reference_construction() {
        let pkce = generate_pkce();
        assert_eq!(pkce.verifier.len(), 43);
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(pkce.verifier.as_bytes());
        assert_eq!(pkce.challenge, URL_SAFE_NO_PAD.encode(digest));
    }

    #[test]
    fn account_id_from_chatgpt_claim() {
        let tokens = TokenResponse {
            id_token: Some(fake_jwt(json!({ "chatgpt_account_id": "acct_1" }))),
            access_token: "not-a-jwt".into(),
            refresh_token: "rt".into(),
            expires_in: Some(60),
        };
        assert_eq!(extract_account_id(&tokens).as_deref(), Some("acct_1"));
    }

    #[test]
    fn account_id_from_nested_auth_claim_and_organizations() {
        let tokens = TokenResponse {
            id_token: Some(fake_jwt(json!({ "https://api.openai.com/auth": { "chatgpt_account_id": "acct_2" } }))),
            access_token: fake_jwt(json!({ "organizations": [{ "id": "org_9" }] })),
            refresh_token: "rt".into(),
            expires_in: None,
        };
        assert_eq!(extract_account_id(&tokens).as_deref(), Some("acct_2"));

        let only_org = TokenResponse {
            id_token: None,
            access_token: fake_jwt(json!({ "organizations": [{ "id": "org_9" }] })),
            refresh_token: "rt".into(),
            expires_in: None,
        };
        assert_eq!(extract_account_id(&only_org).as_deref(), Some("org_9"));
    }

    #[test]
    fn credential_value_shape() {
        let tokens = TokenResponse {
            id_token: Some(fake_jwt(json!({ "chatgpt_account_id": "acct_1" }))),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            expires_in: Some(3600),
        };
        let value = credential_value(BROWSER_METHOD_ID, &tokens);
        assert_eq!(value["type"], "oauth");
        assert_eq!(value["methodID"], BROWSER_METHOD_ID);
        assert_eq!(value["access"], "at");
        assert_eq!(value["refresh"], "rt");
        assert_eq!(value["metadata"]["accountID"], "acct_1");
        let expires = value["expires"].as_f64().unwrap();
        assert!(expires > crate::now_ms());
    }

    #[test]
    fn authorize_url_carries_pkce_and_state() {
        let url = authorize_url("http://localhost:1455/auth/callback", "chal", "st8");
        assert!(url.starts_with(&format!("{ISSUER}/oauth/authorize?")));
        for needle in [
            "client_id=app_EMoamEEZ73f0CkXaXp7hrann",
            "code_challenge=chal",
            "code_challenge_method=S256",
            "state=st8",
            "codex_cli_simplified_flow=true",
            "originator=opencode",
        ] {
            assert!(url.contains(needle), "missing {needle} in {url}");
        }
    }
}
