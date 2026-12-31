//! Saved Growtopia login profile captured from a normal proxy session.
//!
//! Used by the standalone headless client (`client.rs`) so it can connect
//! directly to the Growtopia servers without launching `Growtopia.exe`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::protocol::TextPacket;

pub const PROFILE_PATH: &str = "login_profile.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginProfile {
    /// Raw `GenericText` login packet sent to the main server (e.g. `protocol`, `ltoken`, `platformID`, `adc`).
    pub raw_login: String,
    /// Raw `GenericText` login packet sent to the sub-server after `OnSendToServer`
    /// (contains `tankIDName`, `klv`, `rid`, `mac`, `wk`, `hash`, `hash2`, `game_version`, ...).
    #[serde(default)]
    pub raw_subserver_login: Option<String>,
    /// Last known display name (learned from `OnSpawn`).
    #[serde(default)]
    pub account_name: Option<String>,
    /// Last known Growtopia user ID (learned from `OnSpawn`).
    #[serde(default)]
    pub user_id: Option<i64>,
    /// Unix timestamp (seconds) when the profile was saved.
    #[serde(default)]
    pub saved_at: u64,
    /// Real sub-server address (`ip:port`) from the last `OnSendToServer`.
    #[serde(default)]
    pub last_server: Option<String>,
}

impl LoginProfile {
    pub fn from_raw(raw_login: String) -> Self {
        Self {
            raw_login,
            raw_subserver_login: None,
            account_name: None,
            user_id: None,
            saved_at: now_secs(),
            last_server: None,
        }
    }

    pub fn load() -> Result<Self> {
        Self::load_from(Path::new(PROFILE_PATH))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("could not parse {}", path.display()))
    }

    pub fn load_opt() -> Option<Self> {
        Self::load().ok()
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(Path::new(PROFILE_PATH))
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)
            .with_context(|| format!("could not write {}", path.display()))
    }

    pub fn delete() -> Result<bool> {
        let path = Path::new(PROFILE_PATH);
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(path)
            .with_context(|| format!("could not remove {}", path.display()))?;
        Ok(true)
    }

    pub fn parsed(&self) -> TextPacket {
        TextPacket::parse(&self.raw_login)
    }

    pub fn parsed_subserver(&self) -> Option<TextPacket> {
        self.raw_subserver_login.as_deref().map(TextPacket::parse)
    }

    pub fn game_version(&self) -> Option<String> {
        self.parsed().get("game_version").map(String::from).or_else(|| {
            self.parsed_subserver()
                .and_then(|tp| tp.get("game_version").map(String::from))
        })
    }

    pub fn protocol(&self) -> Option<String> {
        self.parsed().get("protocol").map(String::from).or_else(|| {
            self.raw_subserver_login
                .as_deref()
                .and_then(|s| TextPacket::parse(s).get("protocol").map(String::from))
        })
    }

    pub fn has_ltoken(&self) -> bool {
        self.parsed()
            .get("ltoken")
            .is_some_and(|v| !v.trim().is_empty())
    }

    pub fn has_session_tokens(&self) -> bool {
        let tp = self.parsed();
        tp.get("user").is_some_and(|v| !v.trim().is_empty() && v != "0")
            && tp.get("token").is_some_and(|v| !v.trim().is_empty() && v != "0")
            && tp.get("UUIDToken").is_some_and(|v| !v.trim().is_empty())
    }

    pub fn auth_kind(&self) -> &'static str {
        if self.has_ltoken() {
            "ltoken"
        } else if self.has_session_tokens() {
            "Oturum tokenı (user/UUID)"
        } else {
            "Yok"
        }
    }

    pub fn display_hint(&self) -> String {
        if let Some(name) = self.account_name.as_deref().filter(|s| !s.is_empty()) {
            return name.to_string();
        }
        let tp = self.parsed();
        if let Some(name) = tp.get("tankIDName").filter(|s| !s.is_empty()) {
            return name.to_string();
        }
        if let Some(sub) = self.parsed_subserver() {
            if let Some(name) = sub.get("tankIDName").filter(|s| !s.is_empty()) {
                return name.to_string();
            }
        }
        if let Some(name) = tp.get("requestedName").filter(|s| !s.is_empty()) {
            return name.to_string();
        }
        "Bilinmeyen hesap".to_string()
    }

    /// Login text for the initial connection.
    ///
    /// - If the profile has an `ltoken`, stale sub-server hop fields are
    ///   cleared and `meta` is refreshed from the latest `server_data.php`.
    /// - If the profile only has session tokens (`user`/`token`/`UUIDToken`,
    ///   as captured from a Growtopia 5.x sub-server hop), they are preserved
    ///   so the server can actually authenticate the account.
    pub fn build_initial_login(&self, meta: Option<&str>) -> String {
        let tp = self.parsed();
        let clear_hop = self.has_ltoken();
        let mut out = TextPacket::default();
        for (k, v) in tp.lines() {
            if clear_hop && matches!(k.as_str(), "user" | "token" | "UUIDToken" | "doorID" | "lmode") {
                continue;
            }
            if let Some(val) = v {
                out.set(k, val.clone());
            }
        }
        if let Some(m) = meta.filter(|s| !s.is_empty()) {
            if clear_hop || out.get("meta").is_none_or(str::is_empty) {
                out.set("meta", m);
            }
        }
        if clear_hop {
            out.set("lmode", "1");
        }
        out.render()
    }

    /// Login text for a sub-server hop triggered by `OnSendToServer`.
    pub fn build_subserver_login(
        &self,
        user: i64,
        token: i64,
        uuid_token: &str,
        door_id: &str,
        lmode: i32,
        meta: Option<&str>,
    ) -> String {
        let has_template = self.raw_subserver_login.is_some();
        let tp = self
            .parsed_subserver()
            .unwrap_or_else(|| self.parsed());
        let mut out = TextPacket::default();
        for (k, v) in tp.lines() {
            if let Some(val) = v {
                out.set(k, val.clone());
            }
        }
        if let Some(m) = meta.filter(|s| !s.is_empty()) {
            out.set("meta", m);
        }
        if user > 0 {
            out.set("user", user.to_string());
        }
        // In OnSendToServer, `-1` (and empty UUIDToken) mean "keep your current
        // session token / UUIDToken" on a world-to-world sub-server hop.
        if token != 0 && token != -1 {
            out.set("token", token.to_string());
        }
        if !uuid_token.is_empty() && uuid_token != "-1" {
            out.set("UUIDToken", uuid_token);
        }
        if !door_id.is_empty() {
            out.set("doorID", door_id);
        }
        // Growtopia 5.63 sub-server packet omits `lmode` unless it was present
        // or the server requested a specific non-default mode (e.g. world hop).
        if !has_template || tp.get("lmode").is_some() || lmode > 1 {
            out.set("lmode", lmode.to_string());
        }
        out.render()
    }
}

/// Returns true when a client-to-server `GenericText` packet looks like a
/// Growtopia login packet (as opposed to chat, dialog return, etc.).
pub fn is_login_packet(tp: &TextPacket) -> bool {
    if tp.get("ltoken").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if tp.get("action").is_some() {
        return false;
    }
    tp.get("game_version").is_some() && tp.get("protocol").is_some()
}

/// Builds the updated profile for a captured login packet.
/// A fresh `ltoken` packet completely replaces the previous profile so no
/// stale sub-server template, identity, or server address remains.
fn build_captured_profile(existing: Option<LoginProfile>, text: &str) -> (LoginProfile, &'static str) {
    let tp = TextPacket::parse(text);
    let new_has_ltoken = tp.get("ltoken").is_some_and(|v| !v.is_empty());
    let (mut profile, kind_label) = if new_has_ltoken {
        (LoginProfile::from_raw(text.to_string()), "main (ltoken, overwritten)")
    } else if let Some(mut prev) = existing {
        let label = if prev.has_ltoken() {
            prev.raw_subserver_login = Some(text.to_string());
            "sub-server template"
        } else {
            prev.raw_login = text.to_string();
            prev.raw_subserver_login = Some(text.to_string());
            "sub-server (fallback)"
        };
        (prev, label)
    } else {
        let mut fresh = LoginProfile::from_raw(text.to_string());
        fresh.raw_subserver_login = Some(text.to_string());
        (fresh, "sub-server (fallback)")
    };
    profile.saved_at = now_secs();
    (profile, kind_label)
}

/// Saves a captured client login packet if it looks valid.
pub fn capture_from_text(text: &str) -> bool {
    let tp = TextPacket::parse(text);
    if !is_login_packet(&tp) {
        return false;
    }
    let (profile, kind_label) = build_captured_profile(LoginProfile::load_opt(), text);
    match profile.save() {
        Ok(()) => {
            let keys: Vec<&str> = tp.lines().iter().map(|(k, _)| k.as_str()).collect();
            tracing::info!(
                "saved {kind_label} login to {PROFILE_PATH} (auth: {}, version: {}, keys: {})",
                profile.auth_kind(),
                profile.game_version().unwrap_or_else(|| "?".into()),
                keys.join(",")
            );
            true
        }
        Err(e) => {
            tracing::warn!("could not save login profile: {e:#}");
            false
        }
    }
}

/// Saves the last real sub-server address from `OnSendToServer`.
pub fn update_last_server(addr: &str) {
    let Some(mut profile) = LoginProfile::load_opt() else {
        return;
    };
    if profile.last_server.as_deref() != Some(addr) {
        profile.last_server = Some(addr.to_string());
        if let Err(e) = profile.save() {
            tracing::debug!("could not update last_server: {e:#}");
        }
    }
}

/// Updates the stored account name / user ID after `OnSpawn` identifies us.
pub fn update_identity(name: Option<&str>, user_id: Option<i64>) {
    let Some(mut profile) = LoginProfile::load_opt() else {
        return;
    };
    let mut changed = false;
    if let Some(n) = name.filter(|s| !s.is_empty()) {
        if profile.account_name.as_deref() != Some(n) {
            profile.account_name = Some(n.to_string());
            changed = true;
        }
    }
    if let Some(uid) = user_id {
        if profile.user_id != Some(uid) {
            profile.user_id = Some(uid);
            changed = true;
        }
    }
    if changed {
        if let Err(e) = profile.save() {
            tracing::debug!("could not update login profile identity: {e:#}");
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_login_packet_and_builds_initial_and_subserver() {
        let raw = "requestedName|Test\ntankIDName|MyUser\nltoken|abc123\ngame_version|5.00\nprotocol|210\nmeta|oldmeta\nuser|42\ntoken|99\nUUIDToken|old\ndoorID|0\nlmode|1\n";
        let tp = TextPacket::parse(raw);
        assert!(is_login_packet(&tp));

        let profile = LoginProfile::from_raw(raw.to_string());
        assert!(profile.has_ltoken());
        assert_eq!(profile.game_version().as_deref(), Some("5.00"));
        assert_eq!(profile.protocol().as_deref(), Some("210"));

        let init = TextPacket::parse(&profile.build_initial_login(Some("newmeta")));
        assert_eq!(init.get("meta"), Some("newmeta"));
        assert_eq!(init.get("user"), None);
        assert_eq!(init.get("token"), None);
        assert_eq!(init.get("UUIDToken"), None);
        assert_eq!(init.get("lmode"), Some("1"));
        assert_eq!(init.get("ltoken"), Some("abc123"));

        let sub = TextPacket::parse(&profile.build_subserver_login(7, 8, "newuuid", "DOOR", 1, Some("newmeta")));
        assert_eq!(sub.get("user"), Some("7"));
        assert_eq!(sub.get("token"), Some("8"));
        assert_eq!(sub.get("UUIDToken"), Some("newuuid"));
        assert_eq!(sub.get("doorID"), Some("DOOR"));
        assert_eq!(sub.get("lmode"), Some("1"));
        assert_eq!(sub.get("meta"), Some("newmeta"));
    }

    #[test]
    fn preserves_session_tokens_without_ltoken() {
        let raw = "tankIDName|memobut\ntankIDPass|\nprotocol|230\ngame_version|5.63\nmeta|oldmeta\nuser|234521600\ntoken|12345678\nUUIDToken|abcdef\ndoorID|0\naat|2\n";
        let profile = LoginProfile::from_raw(raw.to_string());
        assert!(!profile.has_ltoken());
        assert!(profile.has_session_tokens());
        assert_eq!(profile.auth_kind(), "Oturum tokenı (user/UUID)");

        let init = TextPacket::parse(&profile.build_initial_login(Some("newmeta")));
        assert_eq!(init.get("user"), Some("234521600"));
        assert_eq!(init.get("token"), Some("12345678"));
        assert_eq!(init.get("UUIDToken"), Some("abcdef"));
        assert_eq!(init.get("doorID"), Some("0"));
        assert_eq!(init.get("meta"), Some("oldmeta"));
        assert_eq!(init.get("lmode"), None);
    }

    #[test]
    fn uses_subserver_template_when_present() {
        let mut profile = LoginProfile::from_raw("protocol|230\nltoken|ltok\nplatformID|0\nadc|1\n".into());
        profile.raw_subserver_login = Some(
            "tankIDName|memobut\ngame_version|5.63\nprotocol|230\nklv|abc\nmeta|old\nuser|1\ntoken|2\nUUIDToken|old\ndoorID|0\naat|2\n".into(),
        );
        assert_eq!(profile.game_version().as_deref(), Some("5.63"));
        assert_eq!(profile.display_hint(), "memobut");

        let init = TextPacket::parse(&profile.build_initial_login(Some("newmeta")));
        assert_eq!(init.get("ltoken"), Some("ltok"));
        assert_eq!(init.get("klv"), None);

        let sub = TextPacket::parse(&profile.build_subserver_login(99, 88, "newuuid", "1", 1, Some("newmeta")));
        assert_eq!(sub.get("klv"), Some("abc"));
        assert_eq!(sub.get("user"), Some("99"));
        assert_eq!(sub.get("token"), Some("88"));
        assert_eq!(sub.get("UUIDToken"), Some("newuuid"));
        assert_eq!(sub.get("meta"), Some("newmeta"));
        assert_eq!(sub.get("lmode"), None);
    }

    #[test]
    fn ignores_chat_packets() {
        let tp = TextPacket::parse("action|input\n|text|hello");
        assert!(!is_login_packet(&tp));
    }

    #[test]
    fn fresh_ltoken_overwrites_stale_fields() {
        let dir = std::env::temp_dir().join(format!("gtproxy_profile_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("login_profile.json");

        let mut old = LoginProfile::from_raw("protocol|230\nltoken|old_token\n".into());
        old.raw_subserver_login = Some("protocol|230\ngame_version|5.63\nuser|111\n".into());
        old.account_name = Some("OldUser".into());
        old.user_id = Some(111);
        old.last_server = Some("1.2.3.4:17000".into());
        old.save_to(&path).unwrap();

        let new_raw = "protocol|230\nltoken|new_token\nplatformID|0,1,1\n";
        let fresh = build_captured_profile(LoginProfile::load_from(&path).ok(), new_raw).0;
        fresh.save_to(&path).unwrap();

        let loaded = LoginProfile::load_from(&path).unwrap();
        assert_eq!(loaded.parsed().get("ltoken"), Some("new_token"));
        assert!(loaded.raw_subserver_login.is_none());
        assert!(loaded.account_name.is_none());
        assert!(loaded.user_id.is_none());
        assert!(loaded.last_server.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
