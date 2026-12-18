//! Keep a rolling mix independent of page navigation and of similarly named playlists.
use super::{
    AppWindow, Context, Effect, PlayerCommand, TrackItem, UiState, context, entry_track, queue_item,
};
use tonearm_core::catalog::{Action, wave::Request};
use tonearm_player::RepeatMode;

#[derive(Clone, Copy)]
pub(super) struct Session {
    pub id: u64,
    pub discover: bool,
    pub active: bool,
    pending: bool,
}

impl Session {
    pub fn active(id: u64, discover: bool) -> Self {
        Self {
            id,
            discover,
            active: true,
            pending: false,
        }
    }
}

impl UiState {
    pub fn wave(&mut self, w: &AppWindow, discover: bool) -> Action {
        self.wave_seq = self.wave_seq.wrapping_add(1);
        self.autoplay = false;
        let session = Session {
            id: self.wave_seq,
            discover,
            active: false,
            pending: true,
        };
        self.wave = Some(session);
        self.wave_request(w, session, Vec::new())
    }

    pub(super) fn cancel_wave_start(&mut self) {
        if self.wave.is_some_and(|session| !session.active) {
            self.wave = None;
        }
    }

    fn wave_request(&self, w: &AppWindow, session: Session, avoid: Vec<String>) -> Action {
        let recent = self
            .store
            .recent_tracks(150)
            .iter()
            .map(entry_track)
            .collect();
        Action::Wave {
            id: session.id,
            refill: session.active,
            request: Request {
                recent,
                current: avoid
                    .last()
                    .cloned()
                    .unwrap_or_else(|| self.playing_uri.clone()),
                avoid,
                seed: chrono::Utc::now().timestamp_millis() as u64,
                discover: session.discover,
                stream_music: w.get_music_available(),
            },
        }
    }

    pub fn refill_wave(&mut self, w: &AppWindow) -> Option<Action> {
        let session = self.wave.as_mut()?;
        let cursor = self.queue.wave.as_ref()?;
        if session.id != cursor.id || !session.active {
            return None;
        }
        self.context_items.clone_from(&cursor.items);
        // Keep the correct occurrence when tracks recur in a short queue.
        if let Some(r) = &mut self.store.resume
            && cursor
                .items
                .get(cursor.index)
                .is_some_and(|t| t.uri == r.uri)
        {
            r.items.clone_from(&cursor.items);
            r.start = cursor.index;
            r.wave = Some(session.discover);
        }
        if session.pending || self.queue.repeat != RepeatMode::Off || self.queue.upcoming.len() > 3
        {
            return None;
        }
        session.pending = true;
        let session = *session;
        let avoid = cursor.items.iter().map(|t| t.uri.clone()).collect();
        Some(self.wave_request(w, session, avoid))
    }

    pub(super) fn wave_ready(
        &mut self,
        w: &AppWindow,
        id: u64,
        refill: bool,
        tracks: Vec<TrackItem>,
    ) -> Vec<Effect> {
        let Some(session) = self
            .wave
            .filter(|s| s.id == id && s.active == refill && s.pending)
        else {
            return Vec::new();
        };
        if refill {
            self.wave = (!tracks.is_empty()).then_some(Session::active(id, session.discover));
            return vec![Effect::Player(PlayerCommand::AppendWave {
                id,
                items: tracks.iter().map(queue_item).collect(),
            })];
        }
        let name = "Моя волна";
        let mut fx = context(&tracks, Some(0), name, None);
        let Some(Effect::Player(PlayerCommand::PlayContext { wave, .. })) = fx.first_mut() else {
            self.wave = None;
            w.set_notice("Нет доступных треков для волны. Добавьте музыку в медиатеку.".into());
            w.set_notice_is_error(true);
            return Vec::new();
        };
        *wave = Some(id);
        let fx = self.activate(
            fx,
            Context {
                title: name.into(),
                ..Default::default()
            },
        );
        self.wave = Some(Session::active(id, session.discover));
        self.mark_context(w);
        w.set_notice("Моя волна · очередь пополняется автоматически".into());
        w.set_notice_is_error(false);
        fx
    }
}
