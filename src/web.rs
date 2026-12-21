//! Steam Community helpers: web sign-in cookies, profile name and avatar, badge page parsing,
//! and reading Steam's binary KeyValues (used in key redemption receipts).

use rand::Rng;
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use std::sync::LazyLock;
use std::time::Duration;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

pub static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .expect("http client")
});

// ------------------------------------------------------------------ web sign-in

#[derive(Deserialize)]
struct Finalize {
    #[serde(default)]
    transfer_info: Vec<Transfer>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Transfer {
    url: String,
    params: TransferParams,
}

#[derive(Deserialize)]
struct TransferParams {
    nonce: String,
    auth: String,
}

fn session_id() -> String {
    let bytes: [u8; 12] = rand::rng().random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Exchanges the account's refresh token for steamcommunity.com cookies, the same way the
/// Steam client does when it opens a community page.
pub async fn community_cookies(steam_id: &str, refresh_token: &str) -> Result<String, String> {
    let sid = session_id();
    let form = reqwest::multipart::Form::new()
        .text("nonce", refresh_token.to_string())
        .text("sessionid", sid.clone())
        .text("redir", "https://steamcommunity.com/login/home/?goto=");
    let res = HTTP
        .post("https://login.steampowered.com/jwt/finalizelogin")
        .header("Origin", "https://steamcommunity.com")
        .header("Referer", "https://steamcommunity.com/")
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("Couldn't reach Steam ({e})"))?;
    let body: Finalize = res.json().await.map_err(|_| "Steam sent an unexpected reply".to_string())?;
    let error = body.error.filter(|e| !e.is_null()).map(|e| format!(" ({e})")).unwrap_or_default();
    let transfer = body
        .transfer_info
        .into_iter()
        .find(|t| t.url.contains("steamcommunity.com"))
        .ok_or(format!("Steam refused the web sign-in{error}"))?;
    let form = reqwest::multipart::Form::new()
        .text("nonce", transfer.params.nonce)
        .text("auth", transfer.params.auth)
        .text("steamID", steam_id.to_string());
    let res = HTTP
        .post(&transfer.url)
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("Couldn't reach Steam Community ({e})"))?;
    let secure = res
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix("steamLoginSecure=").map(|r| r.split(';').next().unwrap_or("").to_string()))
        .filter(|v| !v.is_empty() && v != "deleted")
        .ok_or("Steam Community didn't accept the sign-in")?;
    Ok(format!("steamLoginSecure={secure}; sessionid={sid}"))
}

/// Fallback: a cookie built from a web access token.
pub fn cookies_from_access_token(steam_id: &str, access_token: &str) -> String {
    format!("steamLoginSecure={steam_id}%7C%7C{access_token}; sessionid={}", session_id())
}

// ---------------------------------------------------------------------- profile

/// Public profile name and avatar, from the profile's XML feed.
pub async fn profile(steam_id: &str) -> Option<(String, String)> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<steamID><!\[CDATA\[(.*?)\]\]></steamID>").unwrap());
    static AVATAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<avatarFull><!\[CDATA\[(.*?)\]\]></avatarFull>").unwrap());
    let url = format!("https://steamcommunity.com/profiles/{steam_id}/?xml=1");
    let body = HTTP.get(url).send().await.ok()?.text().await.ok()?;
    let name = NAME.captures(&body).map(|c| c[1].trim().to_string()).unwrap_or_default();
    let avatar = AVATAR.captures(&body).map(|c| c[1].trim().to_string()).unwrap_or_default();
    if name.is_empty() && avatar.is_empty() {
        return None;
    }
    Some((name, avatar))
}

// ----------------------------------------------------------------------- badges

#[derive(Clone, Debug)]
pub struct BadgeGame {
    pub appid: u32,
    pub name: String,
    pub drops: u32,
    pub hours: f64,
}

pub struct BadgePage {
    #[allow(dead_code)]
    pub signed_in: bool,
    pub pages: u32,
    pub games: Vec<BadgeGame>,
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("selector")
}

fn own_text(el: ElementRef) -> String {
    el.children()
        .filter_map(|n| n.value().as_text().map(|t| t.to_string()))
        .collect::<String>()
}

fn clean(s: &str) -> String {
    s.replace('\u{a0}', " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

pub async fn fetch_badge_page(steam_id: &str, page: u32, cookies: &str) -> Result<String, String> {
    let url = format!("https://steamcommunity.com/profiles/{steam_id}/badges/?l=english&p={page}");
    let res = HTTP
        .get(url)
        .header("Cookie", format!("{cookies}; Steam_Language=english"))
        .send()
        .await
        .map_err(|e| format!("Couldn't reach Steam Community ({e})"))?;
    let status = res.status();
    if !status.is_success() {
        return Err(format!("Couldn't read your badge page (HTTP {}). Steam Community may be down.", status.as_u16()));
    }
    res.text().await.map_err(|e| format!("Couldn't read your badge page ({e})"))
}

pub fn parse_badge_page_signed_in(html: &str) -> bool {
    static SIGNED_IN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"g_steamID\s*=\s*"\d+""#).unwrap());
    SIGNED_IN.is_match(html)
}

pub fn parse_badge_page(html: &str) -> BadgePage {
    static SIGNED_IN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"g_steamID\s*=\s*"\d+""#).unwrap());
    static APP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/gamecards/(\d+)").unwrap());
    static NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)").unwrap());
    static HOURS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([\d,.]+)").unwrap());

    let signed_in = SIGNED_IN.is_match(html);
    let doc = Html::parse_document(html);
    let pages = doc
        .select(&sel(".pagelink"))
        .filter_map(|e| e.text().collect::<String>().trim().parse::<u32>().ok())
        .max()
        .unwrap_or(1)
        .clamp(1, 100);

    let mut games = Vec::new();
    let (overlay, progress, title, playtime) = (
        sel("a.badge_row_overlay"),
        sel(".progress_info_bold"),
        sel(".badge_title"),
        sel(".badge_title_stats_playtime"),
    );
    for row in doc.select(&sel(".badge_row")) {
        let Some(href) = row.select(&overlay).next().and_then(|a| a.value().attr("href")) else { continue };
        let Some(appid) = APP.captures(href).and_then(|c| c[1].parse::<u32>().ok()) else { continue };
        let drops = row
            .select(&progress)
            .next()
            .map(|e| e.text().collect::<String>())
            .and_then(|t| NUM.captures(&t).and_then(|c| c[1].parse::<u32>().ok()))
            .unwrap_or(0);
        let name = row.select(&title).next().map(|e| clean(&own_text(e))).unwrap_or_default();
        let hours = row
            .select(&playtime)
            .next()
            .map(|e| e.text().collect::<String>())
            .and_then(|t| HOURS.captures(&t).and_then(|c| c[1].replace(',', "").parse::<f64>().ok()))
            .unwrap_or(0.0);
        games.push(BadgeGame { appid, name, drops, hours });
    }
    BadgePage { signed_in, pages, games }
}

// ------------------------------------------------------------ binary KeyValues

#[derive(Debug, Clone)]
#[allow(dead_code)] // numbers are parsed but only strings are read today
pub enum Kv {
    Map(Vec<(String, Kv)>),
    Str(String),
    Int(i64),
    Float(f32),
}

impl Kv {
    pub fn get(&self, key: &str) -> Option<&Kv> {
        match self {
            Kv::Map(items) => items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Kv::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn children(&self) -> &[(String, Kv)] {
        match self {
            Kv::Map(items) => items,
            _ => &[],
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.data.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(s)
    }
    fn cstr(&mut self) -> Option<String> {
        let start = self.pos;
        let end = start + self.data[start..].iter().position(|b| *b == 0)?;
        self.pos = end + 1;
        Some(String::from_utf8_lossy(&self.data[start..end]).into_owned())
    }
    fn wstr(&mut self) -> Option<String> {
        let mut units = Vec::new();
        loop {
            let b = self.take(2)?;
            let u = u16::from_le_bytes([b[0], b[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        Some(String::from_utf16_lossy(&units))
    }
    fn map(&mut self, depth: u32) -> Option<Kv> {
        if depth > 32 {
            return None;
        }
        let mut items = Vec::new();
        loop {
            let ty = self.byte()?;
            if ty == 8 || ty == 11 {
                return Some(Kv::Map(items));
            }
            let key = self.cstr()?;
            let value = match ty {
                0 => self.map(depth + 1)?,
                1 => Kv::Str(self.cstr()?),
                2 | 4 | 6 => {
                    let b = self.take(4)?;
                    Kv::Int(i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64)
                }
                3 => {
                    let b = self.take(4)?;
                    Kv::Float(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                }
                5 => Kv::Str(self.wstr()?),
                7 | 10 => {
                    let b = self.take(8)?;
                    Kv::Int(i64::from_le_bytes(b.try_into().ok()?))
                }
                _ => return None,
            };
            items.push((key, value));
        }
    }
}

/// Parses binary KeyValues. Returns the top-level map.
pub fn parse_binary_kv(data: &[u8]) -> Option<Kv> {
    let mut r = Reader { data, pos: 0 };
    let mut items = Vec::new();
    while r.pos < data.len() {
        let ty = r.byte()?;
        if ty == 8 || ty == 11 {
            break;
        }
        let key = r.cstr()?;
        if ty != 0 {
            return None;
        }
        items.push((key, r.map(0)?));
    }
    Some(Kv::Map(items))
}

/// Product names from a key redemption receipt.
pub fn receipt_items(data: &[u8]) -> Vec<String> {
    let Some(root) = parse_binary_kv(data) else { return Vec::new() };
    let mut out = Vec::new();
    // The receipt is wrapped in one top-level object ("MessageObject").
    for (_, obj) in root.children() {
        if let Some(items) = obj.get("lineitems") {
            for (_, item) in items.children() {
                if let Some(name) = item.get("ItemDescription").and_then(Kv::as_str) {
                    if !name.is_empty() {
                        out.push(name.to_string());
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_receipt() {
        // MessageObject { lineitems { 0 { PackageID: 42, ItemDescription: "Portal 2" } } }
        let mut d = vec![0u8];
        d.extend(b"MessageObject\0");
        d.push(2);
        d.extend(b"PurchaseStatus\0");
        d.extend(1i32.to_le_bytes());
        d.push(0);
        d.extend(b"lineitems\0");
        d.push(0);
        d.extend(b"0\0");
        d.push(2);
        d.extend(b"PackageID\0");
        d.extend(42i32.to_le_bytes());
        d.push(1);
        d.extend(b"ItemDescription\0Portal 2\0");
        d.extend([8, 8, 8, 8]);
        assert_eq!(receipt_items(&d), vec!["Portal 2".to_string()]);
    }

    #[test]
    fn parses_badges() {
        let html = r#"<script>g_steamID = "7656119";</script>
        <div class="pageLinks"><a class="pagelink">2</a><a class="pagelink">3</a></div>
        <div class="badge_row">
          <a class="badge_row_overlay" href="https://steamcommunity.com/id/x/gamecards/730/"></a>
          <div class="badge_title">Counter-Strike 2&nbsp;<span class="badge_view_details">View details</span></div>
          <div class="badge_title_stats_playtime">1,234.5 hrs on record</div>
          <span class="progress_info_bold">3 card drops remaining</span>
        </div>
        <div class="badge_row">
          <a class="badge_row_overlay" href="https://steamcommunity.com/id/x/gamecards/440/"></a>
          <div class="badge_title">Team Fortress 2</div>
          <span class="progress_info_bold">No card drops remaining</span>
        </div>"#;
        let p = parse_badge_page(html);
        assert!(p.signed_in);
        assert_eq!(p.pages, 3);
        assert_eq!(p.games.len(), 2);
        assert_eq!(p.games[0].appid, 730);
        assert_eq!(p.games[0].name, "Counter-Strike 2");
        assert_eq!(p.games[0].drops, 3);
        assert!((p.games[0].hours - 1234.5).abs() < 0.01);
        assert_eq!(p.games[1].drops, 0);
    }
}
