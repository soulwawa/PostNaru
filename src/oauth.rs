use crate::{
    config::{private_write_new, secret},
    error::{Error, Result},
    gmail::{Credentials, SCOPES, http_client, response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{net::Ipv4Addr, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[derive(Deserialize)]
struct ClientFile {
    installed: DesktopClient,
}
#[derive(Deserialize)]
struct DesktopClient {
    client_id: String,
    client_secret: String,
}

async fn callback_listener(port: u16) -> Result<TcpListener> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?)
}

pub async fn authorize(client_file: &Path, output: &Path, port: u16) -> Result<()> {
    if output.exists() {
        return Err(Error("oauth-output-exists"));
    }
    let client: ClientFile = serde_json::from_str(&secret(client_file)?)
        .map_err(|_| Error("desktop-client-file-invalid"))?;
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = uuid::Uuid::new_v4().to_string();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let listener = callback_listener(port).await?;
    let mut url = reqwest::Url::parse("https://accounts.google.com/o/oauth2/v2/auth")
        .map_err(|_| Error("oauth-url"))?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", client.installed.client_id.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("response_type", "code"),
        ("scope", &SCOPES.join(" ")),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    println!("브라우저에서 승인 URL을 여세요 (비밀번호·인증 코드를 채팅에 보내지 마세요):\n{url}");
    let code=tokio::time::timeout(Duration::from_secs(300),async {
        loop {
            let (mut stream,_)=listener.accept().await?;
            let mut bytes=Vec::new();
            loop {
                let mut buffer=[0_u8;1024];
                let n=tokio::time::timeout(Duration::from_secs(5),stream.read(&mut buffer)).await.map_err(|_| Error("oauth-callback-timeout"))??;
                if n==0 {return Err(Error("oauth-callback-invalid"));}
                bytes.extend_from_slice(&buffer[..n]);
                if bytes.len()>8192 {return Err(Error("oauth-callback-invalid"));}
                if bytes.windows(4).any(|w|w==b"\r\n\r\n") {break;}
            }
            let request=String::from_utf8(bytes).map_err(|_| Error("oauth-callback-invalid"))?;
            let target=request.lines().next().and_then(|l|l.strip_prefix("GET ")).and_then(|s|s.split(' ').next()).ok_or(Error("oauth-callback-invalid"))?;
            let parsed=reqwest::Url::parse(&format!("http://127.0.0.1:{port}{target}")).map_err(|_| Error("oauth-callback-invalid"))?;
            let query:std::collections::HashMap<_,_>=parsed.query_pairs().collect();
            if parsed.path()!="/callback" || query.get("state").map(|s|s.as_ref())!=Some(state.as_str()) {
                stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                continue;
            }
            let code=query.get("code").ok_or(Error("oauth-denied"))?.to_string();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 33\r\nConnection: close\r\n\r\nReturn to the PostNaru terminal.\n").await?;
            return Ok::<_,Error>(code);
        }
    }).await.map_err(|_| Error("oauth-authorization-timeout"))??;
    let res = http_client()?
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", client.installed.client_id.as_str()),
            ("client_secret", client.installed.client_secret.as_str()),
            ("code", &code),
            ("code_verifier", &verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect.as_str()),
        ])
        .send()
        .await
        .map_err(|_| Error("network"))?;
    let token = response(res).await?;
    let scopes: Vec<String> = token["scope"]
        .as_str()
        .ok_or(Error("oauth-scope-response-missing"))?
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if !SCOPES.iter().all(|s| scopes.iter().any(|v| v == s)) {
        return Err(Error("oauth-scopes-missing"));
    }
    let credentials = Credentials {
        client_id: client.installed.client_id,
        client_secret: client.installed.client_secret,
        refresh_token: token["refresh_token"]
            .as_str()
            .ok_or(Error("oauth-refresh-token-missing"))?
            .into(),
        scopes,
    };
    let bytes =
        serde_json::to_vec_pretty(&credentials).map_err(|_| Error("oauth-serialization"))?;
    private_write_new(output, &bytes)?;
    println!("OAuth 파일 저장 완료. 메일·라벨 쓰기 또는 동기화는 시작하지 않았습니다.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn callback_only_listens_on_loopback() {
        let listener = callback_listener(0).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
    }
}
