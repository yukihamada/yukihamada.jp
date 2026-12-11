//! AI チャット(/api/chat)の「1日5回まで匿名・6回目からメール認証」ゲート。
//!
//! - 匿名: 実クライアント IP(Fly の `fly-client-ip`)ごとに JST の1日あたり 5 回まで。
//! - 6 回目以降: メールに 6 桁コード(10分有効・5回まで試行)→ 署名付きトークン(30日)。
//! - 認証済み: メールごとに 1 日 50 回まで(乱用防止)。オーナーのメールは上限なし。
//! - トークン = base64url("email|exp") + "." + hex(HMAC-SHA256(secret, "chat_verify:" + payload))。
//!   秘密鍵は env `CHAT_VERIFY_SECRET`(fly secrets)。
//!
//! 状態はメモリ上(マシン再起動で当日のカウントはリセットされる)。

use std::collections::HashMap;
use std::sync::Mutex;

pub const ANON_DAILY_LIMIT: u32 = 5;
pub const VERIFIED_DAILY_LIMIT: u32 = 50;
pub const OTP_TTL_SECS: u64 = 600;
pub const OTP_MAX_ATTEMPTS: u8 = 5;
pub const TOKEN_TTL_SECS: u64 = 30 * 24 * 3600;
pub const SEND_LIMIT_PER_WINDOW: usize = 3;
pub const SEND_WINDOW_SECS: u64 = 600;

const OWNER_EMAILS: &[&str] = &["mail@yukihamada.jp", "yuki@hamada.tokyo"];

/// JST(UTC+9) の日付番号。
pub fn jst_day(now: u64) -> u64 {
    (now + 9 * 3600) / 86400
}

/// 次の JST 0:00 の unix 秒。
pub fn next_jst_midnight(now: u64) -> u64 {
    (jst_day(now) + 1) * 86400 - 9 * 3600
}

/// 実クライアント IP。Fly では `fly-client-ip` を最優先(X-Forwarded-For は先頭を偽装できる)。
pub fn real_client_ip(headers: &axum::http::HeaderMap) -> String {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    if let Some(v) = get("fly-client-ip").filter(|s| !s.is_empty()) {
        return v;
    }
    // ローカル/非 Fly 環境向けのフォールバック(本番では fly-client-ip が必ず付く)
    if let Some(v) = get("x-forwarded-for") {
        if let Some(last) = v.split(',').map(str::trim).filter(|s| !s.is_empty()).last() {
            return last.to_string();
        }
    }
    "unknown".to_string()
}

/// 日次カウントのキー。IPv6 は /64 単位(一時アドレスを回して上限を逃れるのを防ぐ)。
pub fn quota_ip_key(ip: &str) -> String {
    match ip.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4_mapped() { return v4.to_string(); }
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Ok(std::net::IpAddr::V4(v4)) => v4.to_string(),
        Err(_) => ip.to_string(),
    }
}

/// メールの最低限の検証 + 正規化(小文字化)。トークン区切りの `|` や空白は拒否。
pub fn normalize_email(raw: &str) -> Option<String> {
    let e = raw.trim().to_lowercase();
    if e.len() < 3 || e.len() > 254 { return None; }
    if e.chars().any(|c| c.is_whitespace() || c.is_control() || c == '|' || c == '<' || c == '>' || c == ',' || c == ';') {
        return None;
    }
    let (local, domain) = e.split_once('@')?;
    if local.is_empty() || domain.contains('@') || !domain.contains('.') { return None; }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") { return None; }
    Some(e)
}

pub fn is_owner_email(email: &str) -> bool {
    OWNER_EMAILS.contains(&email)
}

fn hmac_hex(secret: &str, payload: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(b"chat_verify:");
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{:02x}", b)).collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() { return false; }
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

pub fn make_token(secret: &str, email: &str, exp: u64) -> String {
    use base64::Engine;
    let payload = format!("{email}|{exp}");
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
    format!("{b64}.{}", hmac_hex(secret, &payload))
}

/// 署名と有効期限を確認し、正しければメールを返す。
pub fn verify_token(secret: &str, token: &str, now: u64) -> Option<String> {
    use base64::Engine;
    let (b64, sig) = token.trim().split_once('.')?;
    let payload = String::from_utf8(
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64).ok()?,
    ).ok()?;
    if !ct_eq(hmac_hex(secret, &payload).as_bytes(), sig.as_bytes()) { return None; }
    let (email, exp) = payload.rsplit_once('|')?;
    let exp: u64 = exp.parse().ok()?;
    if exp <= now { return None; }
    normalize_email(email)
}

// ── 日次カウント ──

/// key の当日カウントを 1 増やせるなら増やして Ok(使用後の回数)、上限なら Err(現在の回数)。
pub fn take_daily(store: &Mutex<HashMap<String, (u64, u32)>>, key: &str, limit: u32, now: u64) -> Result<u32, u32> {
    let day = jst_day(now);
    let mut map = store.lock().unwrap();
    // 古い日のエントリを掃除(肥大化防止)
    if map.len() > 20_000 {
        map.retain(|_, (d, _)| *d == day);
    }
    let e = map.entry(key.to_string()).or_insert((day, 0));
    if e.0 != day { *e = (day, 0); }
    if e.1 >= limit { return Err(e.1); }
    e.1 += 1;
    Ok(e.1)
}

#[derive(Debug, PartialEq)]
pub enum Gate {
    /// 匿名で許可(当日の使用回数)
    Anon(u32),
    /// 認証済みで許可(メール, 当日の使用回数)
    Verified(String, u32),
    /// 匿名の上限 → メール認証が必要
    NeedVerify { used: u32, invalid_token: bool },
    /// 認証済みでも当日の上限
    VerifiedLimit(String),
}

/// チャット1回ぶんの可否判定(許可時はカウントを消費する)。
pub fn gate(
    store: &Mutex<HashMap<String, (u64, u32)>>,
    secret: Option<&str>,
    ip: &str,
    token: Option<&str>,
    now: u64,
) -> Gate {
    let tok = token.map(str::trim).filter(|t| !t.is_empty());
    let mut invalid_token = false;
    if let Some(t) = tok {
        match secret.and_then(|s| verify_token(s, t, now)) {
            Some(email) => {
                if is_owner_email(&email) {
                    return Gate::Verified(email, 0);
                }
                return match take_daily(store, &format!("email:{email}"), VERIFIED_DAILY_LIMIT, now) {
                    Ok(n) => Gate::Verified(email, n),
                    Err(_) => Gate::VerifiedLimit(email),
                };
            }
            None => invalid_token = true,
        }
    }
    match take_daily(store, &format!("ip:{}", quota_ip_key(ip)), ANON_DAILY_LIMIT, now) {
        Ok(n) => Gate::Anon(n),
        Err(used) => Gate::NeedVerify { used, invalid_token },
    }
}

// ── OTP ──

pub struct OtpEntry {
    pub code: String,
    pub exp: u64,
    pub attempts: u8,
}

#[derive(Debug, PartialEq)]
pub enum OtpCheck {
    Ok,
    Wrong { remaining: u8 },
    TooManyAttempts,
    Expired,
    NotFound,
}

pub fn otp_issue(store: &Mutex<HashMap<String, OtpEntry>>, email: &str, code: &str, now: u64) {
    let mut map = store.lock().unwrap();
    map.retain(|_, e| e.exp > now);
    map.insert(email.to_string(), OtpEntry { code: code.to_string(), exp: now + OTP_TTL_SECS, attempts: 0 });
}

pub fn otp_check(store: &Mutex<HashMap<String, OtpEntry>>, email: &str, code: &str, now: u64) -> OtpCheck {
    let mut map = store.lock().unwrap();
    let Some(e) = map.get_mut(email) else { return OtpCheck::NotFound };
    if now >= e.exp {
        map.remove(email);
        return OtpCheck::Expired;
    }
    if e.attempts >= OTP_MAX_ATTEMPTS {
        return OtpCheck::TooManyAttempts;
    }
    if ct_eq(e.code.as_bytes(), code.trim().as_bytes()) {
        map.remove(email);
        return OtpCheck::Ok;
    }
    e.attempts += 1;
    if e.attempts >= OTP_MAX_ATTEMPTS {
        return OtpCheck::TooManyAttempts;
    }
    OtpCheck::Wrong { remaining: OTP_MAX_ATTEMPTS - e.attempts }
}

/// 未認証で上限に達した時の 401 本文(API/curl 利用者向けの説明つき)。
pub fn need_verify_body(used: u32, invalid_token: bool, now: u64) -> serde_json::Value {
    let msg = if invalid_token {
        "認証トークンが無効か期限切れです。もう一度メールアドレスを確認してください。"
    } else {
        "匿名でのAIチャットは1日5回までです。続けるにはメールアドレスの確認をお願いします（コードをメールでお送りします）。"
    };
    serde_json::json!({
        "need_verify": true,
        "error": msg,
        "used_today": used,
        "free_per_day": ANON_DAILY_LIMIT,
        "resets_at": next_jst_midnight(now),
        "how_to_verify": {
            "1": "POST https://yukihamada.jp/api/chat/verify/send  本文 {\"email\":\"you@example.com\"} → 6桁のコードがメールで届きます（10分有効）",
            "2": "POST https://yukihamada.jp/api/chat/verify/check 本文 {\"email\":\"you@example.com\",\"code\":\"123456\"} → {\"token\":\"...\"} が返ります（30日有効）",
            "3": "以後 /api/chat に ヘッダー 'X-Chat-Token: <token>'（または本文の \"verify_token\"）を付けて送ってください。認証後は1日50回まで使えます。"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "test-secret";
    const NOW: u64 = 1_780_000_000;

    #[test]
    fn sixth_anon_message_needs_verify() {
        let store = Mutex::new(HashMap::new());
        for i in 1..=5 {
            assert_eq!(gate(&store, Some(S), "1.2.3.4", None, NOW), Gate::Anon(i));
        }
        assert_eq!(
            gate(&store, Some(S), "1.2.3.4", None, NOW),
            Gate::NeedVerify { used: 5, invalid_token: false }
        );
        // 別 IP は別カウント
        assert_eq!(gate(&store, Some(S), "5.6.7.8", None, NOW), Gate::Anon(1));
        // JST の翌日になるとリセット
        assert_eq!(gate(&store, Some(S), "1.2.3.4", None, next_jst_midnight(NOW)), Gate::Anon(1));
    }

    #[test]
    fn jst_day_boundary() {
        // 2026-01-01 15:00:00 UTC = 2026-01-02 00:00 JST
        let t = 1_767_279_600u64;
        assert_eq!(jst_day(t), jst_day(t - 1) + 1);
        assert_eq!(next_jst_midnight(t - 1), t);
    }

    #[test]
    fn valid_token_passes_and_forged_rejected() {
        let store = Mutex::new(HashMap::new());
        for _ in 0..5 { gate(&store, Some(S), "9.9.9.9", None, NOW); }
        let tok = make_token(S, "a@example.com", NOW + TOKEN_TTL_SECS);
        assert_eq!(gate(&store, Some(S), "9.9.9.9", Some(&tok), NOW), Gate::Verified("a@example.com".into(), 1));

        // 別の鍵で署名した偽トークン
        let forged = make_token("other-secret", "a@example.com", NOW + TOKEN_TTL_SECS);
        assert_eq!(verify_token(S, &forged, NOW), None);
        assert_eq!(
            gate(&store, Some(S), "9.9.9.9", Some(&forged), NOW),
            Gate::NeedVerify { used: 5, invalid_token: true }
        );
        // 署名はそのままでメールだけ差し替え
        use base64::Engine;
        let sig = tok.split_once('.').unwrap().1;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("b@example.com|{}", NOW + TOKEN_TTL_SECS));
        assert_eq!(verify_token(S, &format!("{b64}.{sig}"), NOW), None);
        // ゴミ
        assert_eq!(verify_token(S, "garbage", NOW), None);
        assert_eq!(verify_token(S, "", NOW), None);
        // 期限切れ
        let old = make_token(S, "a@example.com", NOW - 1);
        assert_eq!(verify_token(S, &old, NOW), None);
        // 秘密鍵未設定ならトークンは通らない
        assert_eq!(
            gate(&store, None, "9.9.9.9", Some(&tok), NOW),
            Gate::NeedVerify { used: 5, invalid_token: true }
        );
    }

    #[test]
    fn verified_daily_cap() {
        let store = Mutex::new(HashMap::new());
        let tok = make_token(S, "c@example.com", NOW + 100);
        for _ in 0..VERIFIED_DAILY_LIMIT {
            assert!(matches!(gate(&store, Some(S), "1.1.1.1", Some(&tok), NOW), Gate::Verified(..)));
        }
        assert_eq!(gate(&store, Some(S), "1.1.1.1", Some(&tok), NOW), Gate::VerifiedLimit("c@example.com".into()));
        // オーナーは上限なし
        let owner = make_token(S, "mail@yukihamada.jp", NOW + 100);
        for _ in 0..(VERIFIED_DAILY_LIMIT + 5) {
            assert!(matches!(gate(&store, Some(S), "1.1.1.1", Some(&owner), NOW), Gate::Verified(..)));
        }
    }

    #[test]
    fn otp_wrong_capped_expired() {
        let store = Mutex::new(HashMap::new());
        otp_issue(&store, "a@example.com", "123456", NOW);
        assert_eq!(otp_check(&store, "a@example.com", "000000", NOW), OtpCheck::Wrong { remaining: 4 });
        assert_eq!(otp_check(&store, "a@example.com", "123456", NOW), OtpCheck::Ok);
        // 使い捨て
        assert_eq!(otp_check(&store, "a@example.com", "123456", NOW), OtpCheck::NotFound);

        // 5 回間違えると正しいコードでも不可
        otp_issue(&store, "a@example.com", "222222", NOW);
        for i in 1..=4u8 {
            assert_eq!(otp_check(&store, "a@example.com", "999999", NOW), OtpCheck::Wrong { remaining: 5 - i });
        }
        assert_eq!(otp_check(&store, "a@example.com", "999999", NOW), OtpCheck::TooManyAttempts);
        assert_eq!(otp_check(&store, "a@example.com", "222222", NOW), OtpCheck::TooManyAttempts);

        // 10 分で失効
        otp_issue(&store, "b@example.com", "333333", NOW);
        assert_eq!(otp_check(&store, "b@example.com", "333333", NOW + OTP_TTL_SECS), OtpCheck::Expired);
    }

    #[test]
    fn email_validation_and_ip() {
        assert_eq!(normalize_email(" A@Example.COM "), Some("a@example.com".into()));
        for bad in ["", "foo", "a@b", "a@@b.com", "a|b@c.com", "a b@c.com", "@c.com", "a@.com", "a@c..com"] {
            assert_eq!(normalize_email(bad), None, "{bad}");
        }
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 2.2.2.2".parse().unwrap());
        assert_eq!(real_client_ip(&h), "2.2.2.2");
        h.insert("fly-client-ip", "3.3.3.3".parse().unwrap());
        assert_eq!(real_client_ip(&h), "3.3.3.3");
    }

    #[test]
    fn ipv6_counted_per_64() {
        assert_eq!(quota_ip_key("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
        assert_eq!(quota_ip_key("::ffff:1.2.3.4"), "1.2.3.4");
        let store = Mutex::new(HashMap::new());
        for i in 0..5 {
            assert!(matches!(gate(&store, Some(S), &format!("2001:db8:1:2::{i}"), None, NOW), Gate::Anon(_)));
        }
        // 同じ /64 の別アドレスでも 6 回目は認証が必要
        assert!(matches!(gate(&store, Some(S), "2001:db8:1:2:ffff::9", None, NOW), Gate::NeedVerify { .. }));
        // 別の /64 は別カウント
        assert_eq!(gate(&store, Some(S), "2001:db8:1:3::1", None, NOW), Gate::Anon(1));
    }
}
