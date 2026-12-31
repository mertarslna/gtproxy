//! Standalone headless Growtopia client.
//!
//! Connects directly to the real Growtopia server using a previously captured
//! `login_profile.json` — no `Growtopia.exe`, no hosts file edit, no CA cert,
//! and no administrator rights needed. Feeds traffic through the same proxy
//! [`Interceptor`], [`commands`], and [`Shared`] snapshot used by the normal
//! proxy so every GUI page (Genel bakış, Özellikler, Dünya, Rulet) works
//! identically on the standalone client.

use anyhow::{Context, Result, anyhow};
use rusty_enet as enet;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::http;
use crate::login_profile::LoginProfile;
use crate::protocol::message::encode_text;
use crate::protocol::{GamePacketType, GameUpdatePacket, Message, MessageType, TextPacket, Variant, VariantList};
use crate::proxy::effect::{Effect, Scheduler};
use crate::proxy::interceptor::Interceptor;
use crate::proxy::session::strip_colors;
use crate::proxy::{Direction, build_snapshot, commands, new_interceptor};
use crate::state::Shared;

type Host = enet::Host<UdpSocket>;

/// Live status reported to the Client page or terminal.
#[derive(Debug, Clone, Default)]
pub struct ClientSnapshot {
    pub running: bool,
    pub connected: bool,
    pub status: String,
    pub error: Option<String>,
    pub server: Option<String>,
    pub account_name: Option<String>,
    pub user_id: Option<i64>,
    pub net_id: Option<i32>,
    pub world: Option<String>,
    /// Position in pixels; divide by 32 for tile coordinates.
    pub pos: Option<(f32, f32)>,
    pub ping_ms: Option<u32>,
    pub world_players: usize,
    pub last_message: Option<String>,
}

/// Running standalone client handle.
pub struct ClientHandle {
    pub shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ClientSnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl ClientHandle {
    pub fn start(cfg: Config, profile: LoginProfile) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared::default());
        let state = Arc::new(Mutex::new(ClientSnapshot {
            running: true,
            status: "Başlatılıyor...".into(),
            account_name: profile.account_name.clone(),
            user_id: profile.user_id,
            ..Default::default()
        }));

        let thread = std::thread::Builder::new()
            .name("gt-client".into())
            .spawn({
                let stop = stop.clone();
                let shared = shared.clone();
                let state = state.clone();
                move || {
                    if let Err(e) = run_loop(cfg, profile, stop.clone(), shared.clone(), state.clone()) {
                        tracing::error!("standalone client stopped: {e:#}");
                        let mut s = state.lock().unwrap();
                        s.running = false;
                        s.connected = false;
                        s.status = "Hata".into();
                        s.error = Some(format!("{e:#}"));
                    } else {
                        let mut s = state.lock().unwrap();
                        s.running = false;
                        s.connected = false;
                        if s.error.is_none() {
                            s.status = "Durduruldu".into();
                        }
                    }
                }
            })
            .context("cannot start standalone client thread")?;

        Ok(Self {
            shared,
            stop,
            state,
            thread: Some(thread),
        })
    }

    pub fn snapshot(&self) -> ClientSnapshot {
        self.state.lock().unwrap().clone()
    }

    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.shared.request_stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs the standalone client in the current terminal until Ctrl+C.
pub fn run_terminal(cfg: Config) -> Result<()> {
    let profile = LoginProfile::load().context(
        "Kayıtlı giriş profili bulunamadı (`login_profile.json`). Önce normal proxy ile 1 kez Growtopia'ya giriş yapın.",
    )?;
    println!(
        "Standalone client başlatılıyor (profil: {}, tür: {}, sürüm: {})...",
        profile.display_hint(),
        profile.auth_kind(),
        profile.game_version().unwrap_or_else(|| "?".into()),
    );

    let handle = ClientHandle::start(cfg, profile)?;
    let stop_flag = handle.stop.clone();
    let _ = std::thread::spawn(move || {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            rt.block_on(async {
                let _ = tokio::signal::ctrl_c().await;
                stop_flag.store(true, Ordering::Relaxed);
            });
        }
    });

    let mut last_line = String::new();
    while !handle.is_finished() {
        let s = handle.snapshot();
        let account = s.account_name.as_deref().unwrap_or("-");
        let world = s.world.as_deref().unwrap_or("Dünya seçme ekranında");
        let pos = match s.pos {
            Some((x, y)) => format!("{:.0}, {:.0} (tile {:.0}, {:.0})", x, y, x / 32.0, y / 32.0),
            None => "-".into(),
        };
        let ping = s.ping_ms.map(|p| format!("{p}ms")).unwrap_or_else(|| "-".into());
        let line = format!("[{}] Hesap: {} | Dünya: {} | Konum: {} | Ping: {}", s.status, account, world, pos, ping);
        if line != last_line {
            println!("{line}");
            last_line = line;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let final_snap = handle.snapshot();
    if let Some(err) = final_snap.error {
        return Err(anyhow!(err));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Redirect {
    addr: SocketAddr,
    token: i64,
    user: i64,
    uuid_token: String,
    door_id: String,
    lmode: i32,
}

struct ClientState {
    host: Host,
    peer: Option<enet::PeerID>,
    connected: bool,
    profile: LoginProfile,
    meta: Option<String>,
    pending_redirect: Option<Redirect>,
    current_redirect: Option<Redirect>,
    snap: Arc<Mutex<ClientSnapshot>>,
    ic: Interceptor,
    scheduler: Scheduler,
    started_at: Instant,
    last_publish: Instant,
    last_state_heartbeat: Instant,
}

impl ClientState {
    fn set_status(&self, status: impl Into<String>) {
        self.snap.lock().unwrap().status = status.into();
    }

    fn send_raw(&mut self, data: Vec<u8>) {
        if let Some(id) = self.peer.filter(|_| self.connected) {
            let pkt = enet::Packet::reliable(data);
            if let Err(e) = self.host.peer_mut(id).send(0, &pkt) {
                tracing::warn!("standalone client send failed: {e:?}");
            }
        } else {
            tracing::debug!("standalone client dropping packet: not connected");
        }
    }

    fn send_text(&mut self, kind: MessageType, text: &str) {
        self.send_raw(encode_text(kind, text));
    }

    fn send_packet(&mut self, pkt: GameUpdatePacket) {
        self.send_raw(Message::Game(pkt).encode());
    }

    fn apply_effects(&mut self) {
        for e in self.ic.take_effects() {
            self.apply(e);
        }
    }

    fn apply(&mut self, e: Effect) {
        match e {
            Effect::ToServer(data) => {
                if let Some(Message::Game(pkt)) = Message::decode(&data) {
                    if pkt.packet_type == GamePacketType::State {
                        if self.ic.session.world.is_none() {
                            tracing::debug!("dropping queued State packet: not in a world");
                            return;
                        }
                        tracing::info!(
                            "client -> server [state] connected={} pos=({:.0},{:.0}) speed=({:.0},{:.0}) tile=({},{}) flags={:?} net_id={}",
                            self.connected,
                            pkt.vec_x,
                            pkt.vec_y,
                            pkt.vec_x2,
                            pkt.vec_y2,
                            pkt.int_x,
                            pkt.int_y,
                            pkt.flags,
                            pkt.net_id,
                        );
                    }
                }
                self.send_raw(data);
            }
            Effect::ToClient(data) => {
                // No game window; surface console/overlay feedback in the Client status panel
                // and keep session.pos in sync with proxy-generated OnSetPos calls.
                if let Some(Message::Game(pkt)) = Message::decode(&data) {
                    if let Some(vl) = VariantList::parse(&pkt.extra) {
                        match vl.function() {
                            Some("OnConsoleMessage" | "OnTextOverlay") => {
                                if let Some(text) = vl.get(1).and_then(Variant::as_str) {
                                    let clean = strip_colors(text);
                                    tracing::info!("[proxy] {clean}");
                                    self.snap.lock().unwrap().last_message = Some(clean);
                                }
                            }
                            Some("OnSetPos") if Some(pkt.net_id) == self.ic.session.net_id => {
                                if let Some(Variant::Vec2(x, y)) = vl.get(1) {
                                    self.ic.session.pos = Some((*x, *y));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Effect::Later(delay, inner) => self.scheduler.push(delay, *inner),
        }
    }

    fn connect(&mut self, addr: SocketAddr) -> Result<()> {
        if let Some(old) = self.peer.take() {
            self.host.peer_mut(old).disconnect_now(0);
            self.host.flush();
        }
        self.connected = false;
        self.scheduler.clear();
        let peer = self.host.connect(addr, 2, 0).with_context(|| format!("cannot connect to {addr}"))?;
        self.peer = Some(peer.id());
        self.ic.session.server = Some(addr);
        let mut s = self.snap.lock().unwrap();
        s.server = Some(addr.to_string());
        s.connected = false;
        Ok(())
    }

    fn sync_snapshots(&mut self, shared: &Shared) {
        if let Some(id) = self.peer.filter(|_| self.connected) {
            let rtt = self.host.peer_mut(id).round_trip_time();
            self.ic.link.server_rtt = Some(rtt);
            self.ic.link.client_rtt = Some(rtt);
            self.snap.lock().unwrap().ping_ms = Some(rtt.as_millis() as u32);
        } else {
            self.ic.link.server_rtt = None;
            self.ic.link.client_rtt = None;
        }
        let me = self.ic.session.net_id;
        {
            let mut s = self.snap.lock().unwrap();
            s.account_name = self.ic.session.name.clone().or_else(|| s.account_name.clone());
            s.user_id = self.ic.session.user_id.or(s.user_id);
            s.net_id = me;
            s.world = self.ic.session.world.clone();
            s.pos = self.ic.session.pos;
            s.world_players = self
                .ic
                .session
                .players
                .keys()
                .filter(|id| Some(**id) != me)
                .count();
        }
        shared.publish(build_snapshot(&self.ic, self.connected, self.connected));
    }

    fn handle_message(&mut self, data: &[u8]) {
        // Feed every server packet through the shared proxy interceptor so
        // inventory, locks, gems, players, worlds, spins, vends, and session
        // state stay in sync for all GUI menus.
        let _ = self.ic.handle(Direction::ToClient, data);
        self.apply_effects();

        let Some(msg) = Message::decode(data) else {
            return;
        };
        match msg {
            Message::ServerHello => {
                let login = match &self.current_redirect {
                    Some(r) => self.profile.build_subserver_login(
                        r.user,
                        r.token,
                        &r.uuid_token,
                        &r.door_id,
                        r.lmode,
                        self.meta.as_deref(),
                    ),
                    None => self.profile.build_initial_login(self.meta.as_deref()),
                };
                tracing::info!(
                    "standalone client: ServerHello received, sending {} login",
                    if self.current_redirect.is_some() { "sub-server" } else { "initial" }
                );
                self.set_status("Giriş paketi gönderildi...");
                self.send_text(MessageType::GenericText, &login);
            }
            Message::Text { text, .. } => {
                tracing::debug!("standalone client text: {text}");
                if text.contains("action|logon_fail") {
                    let msg = self
                        .snap
                        .lock()
                        .unwrap()
                        .last_message
                        .clone()
                        .unwrap_or_else(|| "Giriş başarısız".into());
                    self.ic.session.leave_world();
                    let mut s = self.snap.lock().unwrap();
                    s.world = None;
                    s.pos = None;
                    s.net_id = None;
                    s.world_players = 0;
                    s.status = "Giriş başarısız".into();
                    s.error = Some(msg);
                } else if text.contains("action|log") {
                    let tp = TextPacket::parse(&text);
                    if let Some(m) = tp.get("msg") {
                        let clean = strip_colors(m);
                        tracing::info!("server: {clean}");
                        self.snap.lock().unwrap().last_message = Some(clean);
                    }
                }
            }
            Message::Game(pkt) => self.handle_game(pkt),
            Message::Other { .. } => {}
        }
    }

    fn handle_game(&mut self, pkt: GameUpdatePacket) {
        match pkt.packet_type {
            GamePacketType::CallFunction => {
                let Some(vl) = VariantList::parse(&pkt.extra) else {
                    return;
                };
                self.handle_call(vl);
            }
            GamePacketType::SendMapData => {
                self.set_status("Oyunda");
            }
            GamePacketType::PingRequest => {
                // Growtopia checks PingReply for client tick, reach, and physics constants
                // (real Growtopia.exe sends net_id=2, pos=(96,64), speed=(1000,250)).
                let mut reply = GameUpdatePacket::default();
                reply.packet_type = GamePacketType::PingReply;
                reply.net_id = 2;
                reply.value = (self.started_at.elapsed().as_millis() as u32).saturating_add(30_000);
                reply.vec_x = 96.0;
                reply.vec_y = 64.0;
                reply.vec_x2 = 1000.0;
                reply.vec_y2 = 250.0;
                self.send_packet(reply);
            }
            _ => {}
        }
    }

    fn handle_call(&mut self, vl: VariantList) {
        match vl.function() {
            Some("OnSendToServer") => {
                if let Some(redir) = parse_send_to_server(&vl) {
                    tracing::info!(
                        "standalone client redirecting to sub-server {} (user_set={}, token_set={}, token_neg={}, uuid_len={}, door_id={:?}, lmode={})",
                        redir.addr,
                        redir.user != 0,
                        redir.token != 0,
                        redir.token < 0,
                        redir.uuid_token.len(),
                        redir.door_id,
                        redir.lmode,
                    );
                    self.pending_redirect = Some(redir);
                    self.set_status("Alt sunucuya yönlendiriliyor...");
                    if let Some(id) = self.peer {
                        self.host.peer_mut(id).disconnect_later(0);
                    }
                }
            }
            Some("OnSuperMainStartAcceptLogonHrdxs47254722215a") => {
                tracing::info!("standalone client logon accepted, sending enter_game");
                self.set_status("Oyuna giriliyor...");
                self.send_text(MessageType::GenericText, "action|enter_game\n");
            }
            Some("OnRequestWorldSelectMenu") => {
                let mut s = self.snap.lock().unwrap();
                s.world = None;
                s.pos = None;
                s.net_id = None;
                s.world_players = 0;
                s.status = "Dünya seçme ekranında".into();
            }
            Some("OnSpawn") => {
                let raw = vl.get(1).and_then(Variant::as_str).unwrap_or_default();
                let tp = TextPacket::parse(raw);
                if tp.get("type") == Some("local") {
                    self.set_status("Oyunda");
                }
            }
            Some("OnSetPos") => {
                if let Some(Variant::Vec2(x, y)) = vl.get(1) {
                    tracing::info!("server -> client OnSetPos ({x:.0}, {y:.0})");
                }
            }
            Some("OnConsoleMessage" | "OnTextOverlay") => {
                if let Some(text) = vl.get(1).and_then(Variant::as_str) {
                    let clean = strip_colors(text);
                    if vl.function() == Some("OnConsoleMessage") {
                        tracing::info!("[client] {clean}");
                    }
                    self.snap.lock().unwrap().last_message = Some(clean);
                }
            }
            _ => {}
        }
    }
}

fn run_loop(
    cfg: Config,
    profile: LoginProfile,
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    snap: Arc<Mutex<ClientSnapshot>>,
) -> Result<()> {
    snap.lock().unwrap().status = "server_data.php alınıyor...".into();
    let version = profile.game_version().unwrap_or_else(|| "5.00".into());
    let protocol = profile.protocol().unwrap_or_else(|| "210".into());
    let server_data = {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to build async runtime for server_data")?;
        rt.block_on(http::fetch_server_data(&cfg, &version, &protocol))
            .context("server_data.php alınamadı")?
    };

    let initial_addr = if !profile.has_ltoken() && profile.has_session_tokens() {
        profile
            .last_server
            .as_deref()
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .unwrap_or(server_data.addr)
    } else {
        server_data.addr
    };

    tracing::info!("standalone client connecting to {initial_addr}");
    let sock = UdpSocket::bind("0.0.0.0:0").context("cannot bind UDP socket")?;
    let host = Host::new(
        sock,
        enet::HostSettings {
            peer_limit: 1,
            channel_limit: 2,
            compressor: Some(Box::new(enet::RangeCoder::new())),
            checksum: Some(Box::new(enet::crc32)),
            using_new_packet: true,
            using_new_packet_server: false,
            ..Default::default()
        },
    )
    .context("cannot create ENet client host")?;

    let ic = new_interceptor(Arc::new(cfg));
    let mut state = ClientState {
        host,
        peer: None,
        connected: false,
        profile,
        meta: server_data.meta,
        pending_redirect: None,
        current_redirect: None,
        snap: snap.clone(),
        ic,
        scheduler: Scheduler::default(),
        started_at: Instant::now(),
        last_publish: Instant::now() - Duration::from_millis(250),
        last_state_heartbeat: Instant::now(),
    };

    state.set_status(format!("Sunucuya bağlanıyor ({initial_addr})..."));
    state.connect(initial_addr)?;

    while !stop.load(Ordering::Relaxed) && !shared.stopped() {
        // Run proxy commands queued from the GUI menus (Overview, Features, World, Roulette).
        for line in shared.take_commands() {
            if !commands::run(&mut state.ic, &line) {
                tracing::warn!("unknown command for standalone client: {line}");
            }
            state.apply_effects();
        }

        let mut reconnect: Option<Redirect> = None;
        loop {
            let event = match state.host.service() {
                Ok(Some(e)) => e.no_ref(),
                Ok(None) => break,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::ConnectionReset {
                        break;
                    }
                    return Err(anyhow!("ENet socket hatası: {e}"));
                }
            };
            match event {
                enet::EventNoRef::Connect { peer, .. } => {
                    if state.peer != Some(peer) {
                        continue;
                    }
                    state.connected = true;
                    state.snap.lock().unwrap().connected = true;
                    state.set_status("Bağlandı, ServerHello bekleniyor...");
                    tracing::info!("standalone client ENet connected");
                }
                enet::EventNoRef::Disconnect { peer, .. } => {
                    if state.peer != Some(peer) {
                        continue;
                    }
                    state.peer = None;
                    state.connected = false;
                    state.snap.lock().unwrap().connected = false;
                    if let Some(redir) = state.pending_redirect.take() {
                        reconnect = Some(redir);
                        break;
                    } else {
                        state.set_status("Sunucu bağlantıyı kapattı");
                        tracing::info!("standalone client disconnected by server");
                        state.sync_snapshots(&shared);
                        return Ok(());
                    }
                }
                enet::EventNoRef::Receive { peer, packet, .. } => {
                    if state.peer != Some(peer) {
                        continue;
                    }
                    state.handle_message(packet.data());
                }
            }
        }

        if let Some(mut redir) = reconnect {
            std::thread::sleep(Duration::from_millis(250));
            // On world-to-world hops Growtopia sends `-1` for token/UUIDToken
            // meaning "keep the active session's values". Carry them forward
            // from the previous sub-server connection instead of falling back
            // to potentially stale values in login_profile.json.
            if let Some(prev) = &state.current_redirect {
                if redir.user <= 0 {
                    redir.user = prev.user;
                }
                if redir.token == 0 || redir.token == -1 {
                    redir.token = prev.token;
                }
                if redir.uuid_token.is_empty() || redir.uuid_token == "-1" {
                    redir.uuid_token = prev.uuid_token.clone();
                }
                if redir.door_id.is_empty() {
                    redir.door_id = prev.door_id.clone();
                }
            }
            state.current_redirect = Some(redir.clone());
            state.set_status(format!("Alt sunucuya bağlanıyor ({})...", redir.addr));
            state.connect(redir.addr)?;
        }

        for e in state.scheduler.due() {
            state.apply(e);
        }
        state.ic.tick();
        state.apply_effects();

        // Keep sending a standing State heartbeat while in a world (like Growtopia.exe does)
        // so the server keeps our current position synced for other players.
        if state.connected
            && state.ic.session.world.is_some()
            && state.ic.teleport.busy_until.is_none_or(|t| Instant::now() >= t)
            && state.last_state_heartbeat.elapsed() >= Duration::from_millis(500)
        {
            if let Some((x, y)) = state.ic.session.pos {
                state.last_state_heartbeat = Instant::now();
                let mut flags = crate::protocol::game_packet::PacketFlags::STANDING;
                flags.set(
                    crate::protocol::game_packet::PacketFlags::FACING_LEFT,
                    state.ic.session.facing_left,
                );
                let pkt = GameUpdatePacket {
                    packet_type: GamePacketType::State,
                    net_id: 0,
                    vec_x: x,
                    vec_y: y,
                    int_x: -1,
                    int_y: -1,
                    flags,
                    ..Default::default()
                };
                state.send_packet(pkt);
            }
        }

        if state.last_publish.elapsed() >= Duration::from_millis(200) {
            state.last_publish = Instant::now();
            state.sync_snapshots(&shared);
        }

        if state.peer.is_some() {
            state.host.flush();
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    if let Some(id) = state.peer.take() {
        state.host.peer_mut(id).disconnect_now(0);
        state.host.flush();
    }
    state.sync_snapshots(&shared);
    Ok(())
}

/// Parses `OnSendToServer` variants:
/// `[1] port`, `[2] token`, `[3] user`, `[4] "ip|doorID|UUIDToken"`, `[5] lmode`.
fn parse_send_to_server(vl: &VariantList) -> Option<Redirect> {
    let port = u16::try_from(vl.get(1)?.as_i64()?).ok()?;
    let token = vl.get(2).and_then(Variant::as_i64).unwrap_or(0);
    let user = vl.get(3).and_then(Variant::as_i64).unwrap_or(0);
    let target = vl.get(4)?.as_str()?;
    let mut parts = target.split('|');
    let ip = parts.next()?;
    let door_id = parts.next().unwrap_or_default().to_string();
    let uuid_token = parts.next().unwrap_or_default().to_string();
    let lmode = vl.get(5).and_then(Variant::as_i64).unwrap_or(1) as i32;
    let addr = (ip, port).to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)?;
    Some(Redirect {
        addr,
        token,
        user,
        uuid_token,
        door_id,
        lmode,
    })
}

#[cfg(test)]
fn parse_pos_xy(val: Option<&str>) -> Option<(f32, f32)> {
    let (x, y) = val?.split_once('|')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pos_xy_and_send_to_server() {
        assert_eq!(parse_pos_xy(Some("128.5|64")), Some((128.5, 64.0)));
        assert_eq!(parse_pos_xy(None), None);

        let vl = VariantList::new(vec![
            Variant::String("OnSendToServer".into()),
            Variant::Signed(17091),
            Variant::Signed(111),
            Variant::Signed(222),
            Variant::String("127.0.0.1|DOOR1|UUID99".into()),
            Variant::Signed(1),
        ]);
        let r = parse_send_to_server(&vl).unwrap();
        assert_eq!(r.addr, "127.0.0.1:17091".parse().unwrap());
        assert_eq!(r.token, 111);
        assert_eq!(r.user, 222);
        assert_eq!(r.door_id, "DOOR1");
        assert_eq!(r.uuid_token, "UUID99");
        assert_eq!(r.lmode, 1);
    }
}
