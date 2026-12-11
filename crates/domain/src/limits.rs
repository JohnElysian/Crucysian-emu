//! Every capacity limit the server applies, in one place: the `[limits]` section of
//! the configuration (config/default.toml lists and explains each one).
//!
//! A value of 0 where noted means "work it out": from `server.max_sessions` or from
//! this computer's core count, so raising the player cap raises everything sized by
//! it. These are the only capacity limits; the code holds no others. (What remains
//! as constants in code is Crucible's own rules and wire facts, such as the 37-unit
//! character name or the 195-entry marshal table, and bounds on reading the
//! client's own data files.)
use serde::{Deserialize, Serialize};

/// The player cap when the configuration names none.
pub const DEFAULT_MAX_SESSIONS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerLimits {
    // Logging in.
    /// Connections still logging in or asking for their queue position, on top
    /// of the players admitted. 0 = a quarter of max_sessions.
    pub login_connections: usize,
    /// Connections the operating system holds before the server accepts them.
    /// 0 = twice max_sessions (each login opens two). Windows honours up to 65,535.
    pub listen_backlog: usize,
    /// How long one login may take, its password check included.
    pub handshake_seconds: u64,
    /// How long the server waits for each login packet.
    pub handshake_idle_seconds: u64,
    pub handshake_packet_bytes: usize,
    /// Queue-position checks one connection may make, and how long it may keep asking.
    pub queue_rounds: usize,
    pub queue_status_seconds: u64,
    /// Refusal notices ("server full", "shutting down") being written at once.
    pub refusals_in_flight: usize,
    /// Password checks run at once. 0 = one per core.
    pub password_workers: usize,
    /// Password checks waiting their turn. 0 = max_sessions.
    pub password_queue: usize,

    // A player's session.
    /// Largest request a client may send.
    pub session_request_bytes: usize,
    pub session_idle_seconds: u64,
    pub session_frame_seconds: u64,
    pub session_write_seconds: u64,
    /// How long one call may take before the client is told it failed.
    pub call_seconds: u64,
    /// Notifications already waiting that go out in one socket write, and their bytes.
    pub notice_batch: usize,
    pub notice_batch_bytes: usize,

    // Work behind the calls.
    /// Blocking jobs running at once (most wait on the database).
    pub blocking_jobs: usize,
    /// Operating-system threads the runtime may start for blocking work in all
    /// (storage readers, blocking jobs and heavy jobs share them).
    pub blocking_threads: usize,
    /// Jobs that may wait for a running slot, per slot.
    pub blocking_waiting_per_job: usize,
    /// CPU-heavy jobs (encrypting a huge reply) at once. 0 = half the cores.
    pub heavy_jobs: usize,
    /// Database reader connections. 0 = two per core.
    pub storage_readers: usize,
    /// Database writes waiting for the writer.
    pub writer_queue: usize,
    /// Prepared statements each database connection keeps.
    pub statement_cache: usize,

    // What the server sends to players.
    /// Messages waiting for one session (station and channel broadcasts wait in
    /// their shared feeds instead and do not count here).
    pub session_messages: usize,
    pub session_bytes: usize,
    /// Everything waiting to be sent, across all sessions.
    pub output_budget_bytes: usize,
    /// Messages in one queued (not fed) batch: its recipients times its events.
    pub broadcast_messages: usize,
    /// Calls the server makes to clients (chat invitations) at once, and per session.
    pub client_calls: usize,
    pub client_calls_per_session: usize,
    pub client_call_bytes: usize,
    /// Events a station or channel feed keeps for members still to be sent them.
    pub feed_backlog: usize,
    /// Feed appends between two clean-ups of events every member has been sent.
    pub feed_trim_interval: usize,

    // Sizes on the wire.
    pub request_nodes: usize,
    pub request_depth: usize,
    pub request_items: usize,
    pub request_shared: usize,
    pub reply_bytes: usize,
    pub reply_nodes: usize,
    pub reply_depth: usize,
    pub reply_items: usize,
    pub reply_shared: usize,

    // Crowds.
    /// Pilots docked in one station. 0 = max_sessions.
    pub station_guests: usize,
    /// Members of one Local, constellation, region or corporation channel.
    /// 0 = max_sessions.
    pub channel_members: usize,
    /// Members of one player-made channel (Crucible allows 50).
    pub player_channel_members: usize,
    /// Live chat channels across the server. 0 = three per session (at least 256).
    pub chat_channels: usize,
    pub chat_channels_per_session: usize,
    pub chat_history: usize,
    /// Chat lines a pilot may send in a burst, and per second after it.
    pub chat_rate_burst: u32,
    pub chat_messages_per_second: f64,
    /// Members (players and NPCs) of one corporation's roster.
    pub corporation_members: usize,
    /// Pilots being published to clients at once. 0 = max_sessions.
    pub character_publications: usize,
    /// Pilots whose ship attributes stay prepared. 0 = max_sessions.
    pub dogma_pilots: usize,
    /// Bound service objects (inventories, corp offices, registries a client binds)
    /// held for all sessions together, and for one session. 0 = 64 x max_sessions.
    pub bound_objects: usize,
    pub bound_objects_per_session: usize,
    /// Pilots whose items stay in memory, ready to send; the least recently read
    /// are dropped first and read again on demand. 0 = twice max_sessions.
    pub item_owners: usize,
    /// Items one container (hangar, ship, can) lists in one reply.
    pub container_items: usize,
    /// Space: pending commands one solar system holds (moves, undocks, docks).
    /// 0 = max_sessions.
    pub space_commands: usize,
    /// Space: moving balls (ships) one solar system holds on top of its fixed
    /// celestials and stations. 0 = max_sessions.
    pub space_ships: usize,
    /// Space: seconds an empty solar system stays loaded before it is released.
    pub space_idle_seconds: u64,
    /// Space: the most dummy targets one `/dummy` command places.
    pub space_dummies: u32,
    /// Space: jetcans and player wrecks one solar system holds.
    pub space_containers: usize,
    pub npc_spawn_max: u32,
    pub npc_max_per_system: usize,
    pub sentry_engage_range_m: f64,
    pub concord_response_delay_seconds: [u64; 6],
    pub concord_hold_seconds: u64,
    pub wave_max: u32,
    /// Pilots training skills whose updates are tracked. 0 = max_sessions.
    pub skill_update_pilots: usize,
    /// Sessions waiting for the same bulk data source to load. 0 = max_sessions.
    pub bulk_waiters: usize,
    pub bulk_decode_bytes: usize,
    pub bulk_cached_sources: usize,
    pub bulk_expiry_seconds: u64,

    // The web service the client uses (news, portraits).
    pub web_connections: usize,
    pub portrait_cache_entries: usize,
    pub portrait_cache_bytes: usize,
}
const MIB: usize = 1024 * 1024;
impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            login_connections: 0,
            listen_backlog: 0,
            handshake_seconds: 45,
            handshake_idle_seconds: 10,
            handshake_packet_bytes: 65_536,
            queue_rounds: 8,
            queue_status_seconds: 1200,
            refusals_in_flight: 64,
            password_workers: 0,
            password_queue: 0,
            session_request_bytes: 2 * MIB,
            session_idle_seconds: 30,
            session_frame_seconds: 60,
            session_write_seconds: 120,
            call_seconds: 120,
            notice_batch: 256,
            notice_batch_bytes: 256 * 1024,
            blocking_jobs: 512,
            blocking_threads: 1024,
            blocking_waiting_per_job: 256,
            heavy_jobs: 0,
            storage_readers: 0,
            writer_queue: 1024,
            statement_cache: 4096,
            session_messages: 4096,
            session_bytes: 8 * MIB,
            output_budget_bytes: 4096 * MIB,
            broadcast_messages: 65_536,
            client_calls: 256,
            client_calls_per_session: 4,
            client_call_bytes: 32 * 1024,
            feed_backlog: 4_000_000,
            feed_trim_interval: 1024,
            request_nodes: 65_536,
            request_depth: 32,
            request_items: 16_384,
            request_shared: 65_536,
            reply_bytes: 32 * MIB,
            reply_nodes: 4 * MIB,
            reply_depth: 32,
            reply_items: MIB,
            reply_shared: 4 * MIB,
            station_guests: 0,
            channel_members: 0,
            player_channel_members: 50,
            chat_channels: 0,
            chat_channels_per_session: 16,
            chat_history: 100,
            chat_rate_burst: 8,
            chat_messages_per_second: 2.0,
            corporation_members: 100_000,
            character_publications: 0,
            dogma_pilots: 0,
            bound_objects: 0,
            bound_objects_per_session: 64,
            item_owners: 0,
            container_items: 10_000,
            space_commands: 0,
            space_ships: 0,
            space_idle_seconds: 300,
            space_dummies: 20,
            space_containers: 5_000,
            npc_spawn_max: 2_000,
            npc_max_per_system: 2_000,
            sentry_engage_range_m: 150_000.0,
            concord_response_delay_seconds: [19, 14, 10, 7, 6, 6],
            concord_hold_seconds: 120,
            wave_max: 10,
            skill_update_pilots: 0,
            bulk_waiters: 0,
            bulk_decode_bytes: 128 * MIB,
            bulk_cached_sources: 2,
            bulk_expiry_seconds: 120,
            web_connections: 1024,
            portrait_cache_entries: 64,
            portrait_cache_bytes: 8 * MIB,
        }
    }
}
fn or(value: usize, derived: usize) -> usize {
    if value == 0 { derived.max(1) } else { value }
}
fn cores() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}
impl ServerLimits {
    pub fn connections_for(&self, sessions: usize) -> usize {
        sessions.saturating_add(or(self.login_connections, sessions / 4))
    }
    pub fn listen_backlog_for(&self, sessions: usize) -> usize {
        or(self.listen_backlog, sessions.saturating_mul(2))
    }
    pub fn password_workers(&self) -> usize {
        or(self.password_workers, cores())
    }
    pub fn password_queue_for(&self, sessions: usize) -> usize {
        or(self.password_queue, sessions)
    }
    pub fn heavy_jobs(&self) -> usize {
        or(self.heavy_jobs, cores() / 2)
    }
    pub fn storage_readers(&self) -> usize {
        or(self.storage_readers, cores() * 2)
    }
    pub fn station_guests_for(&self, sessions: usize) -> usize {
        or(self.station_guests, sessions)
    }
    pub fn channel_members_for(&self, sessions: usize) -> usize {
        or(self.channel_members, sessions)
    }
    pub fn chat_channels_for(&self, sessions: usize) -> usize {
        or(self.chat_channels, sessions.saturating_mul(3).max(256))
    }
    pub fn character_publications_for(&self, sessions: usize) -> usize {
        or(self.character_publications, sessions)
    }
    pub fn dogma_pilots_for(&self, sessions: usize) -> usize {
        or(self.dogma_pilots, sessions)
    }
    pub fn bound_objects_for(&self, sessions: usize) -> usize {
        or(self.bound_objects, sessions.saturating_mul(64))
    }
    pub fn item_owners_for(&self, sessions: usize) -> usize {
        or(self.item_owners, sessions.saturating_mul(2))
    }
    pub fn space_commands_for(&self, sessions: usize) -> usize {
        or(self.space_commands, sessions)
    }
    pub fn space_ships_for(&self, sessions: usize) -> usize {
        or(self.space_ships, sessions)
    }
    pub fn skill_update_pilots_for(&self, sessions: usize) -> usize {
        or(self.skill_update_pilots, sessions)
    }
    pub fn bulk_waiters_for(&self, sessions: usize) -> usize {
        or(self.bulk_waiters, sessions)
    }
    /// Every limit must allow at least one of what it bounds.
    pub fn validate(&self) -> Result<(), String> {
        let positive = [
            ("blocking_threads", self.blocking_threads),
            ("container_items", self.container_items),
            ("bound_objects_per_session", self.bound_objects_per_session),
            ("handshake_seconds", self.handshake_seconds as usize),
            ("handshake_idle_seconds", self.handshake_idle_seconds as usize),
            ("handshake_packet_bytes", self.handshake_packet_bytes),
            ("queue_rounds", self.queue_rounds),
            ("queue_status_seconds", self.queue_status_seconds as usize),
            ("refusals_in_flight", self.refusals_in_flight),
            ("session_request_bytes", self.session_request_bytes),
            ("session_idle_seconds", self.session_idle_seconds as usize),
            ("session_frame_seconds", self.session_frame_seconds as usize),
            ("session_write_seconds", self.session_write_seconds as usize),
            ("call_seconds", self.call_seconds as usize),
            ("notice_batch", self.notice_batch),
            ("notice_batch_bytes", self.notice_batch_bytes),
            ("blocking_jobs", self.blocking_jobs),
            ("blocking_waiting_per_job", self.blocking_waiting_per_job),
            ("writer_queue", self.writer_queue),
            ("statement_cache", self.statement_cache),
            ("session_messages", self.session_messages),
            ("session_bytes", self.session_bytes),
            ("output_budget_bytes", self.output_budget_bytes),
            ("client_calls", self.client_calls),
            ("client_calls_per_session", self.client_calls_per_session),
            ("client_call_bytes", self.client_call_bytes),
            ("feed_backlog", self.feed_backlog),
            ("feed_trim_interval", self.feed_trim_interval),
            ("broadcast_messages", self.broadcast_messages),
            ("request_nodes", self.request_nodes),
            ("request_depth", self.request_depth),
            ("request_items", self.request_items),
            ("request_shared", self.request_shared),
            ("reply_bytes", self.reply_bytes),
            ("reply_nodes", self.reply_nodes),
            ("reply_depth", self.reply_depth),
            ("reply_items", self.reply_items),
            ("reply_shared", self.reply_shared),
            ("player_channel_members", self.player_channel_members),
            ("chat_channels_per_session", self.chat_channels_per_session),
            ("chat_history", self.chat_history),
            ("corporation_members", self.corporation_members),
            ("bulk_decode_bytes", self.bulk_decode_bytes),
            ("bulk_cached_sources", self.bulk_cached_sources),
            ("bulk_expiry_seconds", self.bulk_expiry_seconds as usize),
            ("web_connections", self.web_connections),
            ("portrait_cache_entries", self.portrait_cache_entries),
            ("portrait_cache_bytes", self.portrait_cache_bytes),
        ];
        if let Some((name, _)) = positive.iter().find(|(_, value)| *value == 0) {
            return Err(format!("limits.{name} must be at least 1"));
        }
        if self.chat_rate_burst == 0
            || !self.chat_messages_per_second.is_finite()
            || self.chat_messages_per_second <= 0.0
        {
            return Err("limits.chat_rate_burst and chat_messages_per_second must be positive".into());
        }
        if self.feed_backlog < 2 {
            return Err("limits.feed_backlog must be at least 2".into());
        }
        Ok(())
    }
}
