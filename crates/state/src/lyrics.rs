use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{App, Context, Entity, Task};
use music::lyrics::LOCAL;
use music::lyrics::code::{self, CodeDialect, CodeLine, CodeOrigin};
use music::lyrics::code_ai::{self, AiConfig, RateLimited};
use music::{Lyrics as Sheet, LyricsHit, LyricsProvider, LyricsQuery, Track, TrackKey};
use tokio::task::JoinSet;

use crate::sheets::{Sheets, Unsaved};
use crate::{AppSettings, Io, Playback, Queue, RomanizationScripts, Session, join};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LyricsState {
    Idle,
    Loading,
    Ready,
    Instrumental,
    Missing,
    Failed(String),
}

const SAVE_DELAY: Duration = Duration::from_millis(800);
const CODE_AI_DEBOUNCE: Duration = Duration::from_millis(2500);
const CODE_AI_COOLDOWN: Duration = Duration::from_secs(30);
const CODE_CACHE_CAPACITY: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveCodeSheet {
    track_key: String,
    fingerprint: u64,
    pub dialect: CodeDialect,
    pub origin: CodeOrigin,
    pub uses_romanized: bool,
    pub header: Arc<[CodeLine]>,
    pub lines: Arc<[CodeLine]>,
    pub interlude: CodeLine,
    pub footer: CodeLine,
}

/// How many tracks keep their answer in memory. The rest are read back from the cache database,
/// so this only has to cover the track playing, the next one and a few just played.
const RECENT: usize = 16;

pub struct Lyrics {
    state: LyricsState,
    hits: Vec<LyricsHit>,
    chosen: usize,
    picked: bool,
    settled: bool,
    revision: u64,
    following: Option<String>,
    /// The answers looked at most recently, newest first.
    recent: VecDeque<(String, Found)>,
    store: Sheets,
    /// Answers found since the last save, written together once lookups go quiet.
    unsaved: Vec<Unsaved>,
    providers: Vec<Arc<dyn LyricsProvider>>,
    enabled_providers: Vec<String>,
    /// The order of the sources the answer on show was ranked by. A new order looks the track
    /// up again, from what is held, so the source now ranked first is the one shown.
    priority: Vec<String>,
    playback: Entity<Playback>,
    queue: Entity<Queue>,
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    io: Io,
    task: Option<Task<()>>,
    ahead: Option<Task<()>>,
    ahead_of: Option<String>,
    save: Option<Task<()>>,
    /// File revision (mtime) of the local lyrics source to enable realtime hot-reload.
    local_revision: Option<u64>,
    code_sheet: Option<ActiveCodeSheet>,
    code_revision: u64,
    code_task: Option<Task<()>>,
    code_retry: Option<Task<()>>,
    code_job: Option<(String, CodeDialect, u64)>,
    code_cooldown_until: Option<Instant>,
    code_settings: (bool, CodeDialect, Option<RomanizationScripts>),
    ai_config: AiConfig,
    /// Moves the old lyrics.json into the cache database, once.
    _migration: Task<()>,
}

impl Lyrics {
    pub fn new(
        playback: Entity<Playback>,
        queue: Entity<Queue>,
        session: Entity<Session>,
        settings: Entity<AppSettings>,
        providers: Vec<Arc<dyn LyricsProvider>>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&playback, |this, _, cx| {
            this.follow(cx);
            this.prefetch(cx);
        })
        .detach();
        // a lookup ahead that waited on the current track's is started on a later tick
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| {
            this.follow(cx);
            this.prefetch(cx);
        })
        .detach();
        cx.observe(&queue, |this, _, cx| this.prefetch(cx)).detach();
        cx.observe(&settings, |this, settings, cx| {
            this.sync_code_settings(cx);
            let settings = settings.read(cx);
            let enabled = settings.lyrics_providers();
            let priority = settings.lyrics_provider_priority();
            if enabled == this.enabled_providers && priority == this.priority {
                return;
            }
            this.enabled_providers = enabled.to_vec();
            this.priority = priority;
            this.task = None;
            this.ahead = None;
            this.ahead_of = None;
            this.forget(cx);
            this.follow(cx);
        })
        .detach();
        let enabled_providers = settings.read(cx).lyrics_providers().to_vec();
        let priority = settings.read(cx).lyrics_provider_priority();
        let store = Sheets::new(storage::Cache::standard());
        let moving = store.clone();
        let migration = cx
            .background_executor()
            .spawn(async move { moving.migrate() });
        let ai_config = code_ai::load();
        let code_settings = {
            let s = settings.read(cx);
            (
                s.code_lyrics(),
                s.code_lyrics_dialect(),
                s.romanized_lyrics().then(|| s.romanization_scripts()),
            )
        };
        Self {
            state: LyricsState::Idle,
            hits: Vec::new(),
            chosen: 0,
            picked: false,
            settled: false,
            revision: 0,
            following: None,
            recent: VecDeque::new(),
            store,
            unsaved: Vec::new(),
            providers,
            enabled_providers,
            priority,
            playback,
            queue,
            session,
            settings,
            io,
            task: None,
            ahead: None,
            ahead_of: None,
            save: None,
            local_revision: None,
            code_sheet: None,
            code_revision: 0,
            code_task: None,
            code_retry: None,
            code_job: None,
            code_cooldown_until: None,
            code_settings,
            ai_config,
            _migration: migration,
        }
    }

    pub fn state(&self) -> &LyricsState {
        &self.state
    }

    pub fn following(&self) -> Option<&str> {
        self.following.as_deref()
    }

    pub fn hits(&self) -> &[LyricsHit] {
        &self.hits
    }

    pub fn current(&self) -> Option<&LyricsHit> {
        self.hits.get(self.chosen)
    }

    pub fn chosen(&self) -> usize {
        self.chosen
    }

    pub fn enabled_providers(&self) -> &[String] {
        &self.enabled_providers
    }

    pub fn priority(&self) -> &[String] {
        &self.priority
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn choose(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.hits.len() || index == self.chosen {
            return;
        }
        self.chosen = index;
        self.picked = true;
        self.revision = self.revision.wrapping_add(1);
        self.refresh_code_sheet(cx);
        cx.notify();
    }

    pub fn code_sheet(&self) -> Option<&ActiveCodeSheet> {
        self.code_sheet.as_ref()
    }

    pub fn code_revision(&self) -> u64 {
        self.code_revision
    }

    pub fn code_rate_limited(&self) -> bool {
        self.code_cooldown_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn code_generating(&self) -> bool {
        self.code_job.is_some()
    }

    pub fn ai_config(&self) -> &AiConfig {
        &self.ai_config
    }

    pub fn save_ai_config(
        &mut self,
        config: AiConfig,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        code_ai::store(&config)?;
        self.ai_config = config;
        self.code_cooldown_until = None;
        self.clear_code_cache(cx);
        Ok(())
    }

    pub fn clear_ai_config(&mut self, cx: &mut Context<Self>) {
        code_ai::forget();
        self.ai_config = AiConfig::default();
        self.code_cooldown_until = None;
        self.clear_code_cache(cx);
    }

    pub fn test_ai_config(&self, config: AiConfig, cx: &App) -> Task<anyhow::Result<()>> {
        let task = self
            .io
            .spawn(async move { code_ai::test_connection(&config).await });
        cx.background_executor().spawn(async move {
            task.await
                .map_err(|error| anyhow::anyhow!("ai test task failed: {error}"))?
        })
    }

    /// Clears any cached AI rewrites and triggers a fresh generation for the active track.
    pub fn clear_code_cache(&mut self, cx: &mut Context<Self>) {
        let cache = self.store.cache().clone();
        let io = self.io.clone();
        self.set_code_sheet(None);
        self.code_task = None;
        self.code_retry = None;
        self.code_job = None;
        self.code_task = Some(cx.spawn(async move |this, cx| {
            let _ = io
                .spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || cache.clear_code_lyrics()).await;
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.code_task = None;
                this.refresh_code_sheet(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Re-evaluates Code Mode eligibility when network availability changes.
    pub fn retry_code_sheet(&mut self, cx: &mut Context<Self>) {
        self.refresh_code_sheet(cx);
        cx.notify();
    }

    /// Re-evaluates local lyrics from disk immediately for the current track and selects them.
    pub fn reload_local(&mut self, cx: &mut Context<Self>) {
        let shown = self.playback.read(cx).shown_track(cx);
        let Some(track) = shown.as_ref() else {
            return;
        };
        let Some(id) = track.id.as_deref() else {
            return;
        };
        let query = self.query(track, id, cx);
        let Some(local_provider) = self.providers.iter().find(|p| p.name() == LOCAL).cloned()
        else {
            return;
        };
        self.local_revision = local_provider.revision(&query);
        self.reload_local_lyrics(id.to_owned(), query, cx);
    }

    pub fn active_line(&self, cx: &Context<Self>) -> Option<usize> {
        let music::Lyrics::Synced { lines } = &self.current()?.lyrics else {
            return None;
        };
        let playback = self.playback.read(cx);
        let position = playback.shown_time(cx).0;
        music::lyrics::active(lines, position)
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        let shown = self.playback.read(cx).shown_track(cx);
        let Some(track) = shown.as_ref() else {
            return self.forget(cx);
        };
        let Some(id) = track.id.as_deref().filter(|id| !music::is_station_id(id)) else {
            return self.forget(cx);
        };
        let query = self.query(track, id, cx);
        if self.following.as_deref() == Some(id) {
            self.hot_reload_if_changed(id, track, &query, cx);
            return;
        }
        self.local_revision = None;
        let (track, id) = (track.clone(), id.to_owned());
        self.following = Some(id.clone());
        self.chosen = 0;
        self.picked = false;
        self.settled = false;
        self.revision = self.revision.wrapping_add(1);

        // A file's own lyrics are never cached, so an edit to its tags shows on the next play.
        if !self.reads_file(&id, cx)
            && let Some(found) = self.recall(&id)
            && self
                .asked(&id, cx)
                .iter()
                .all(|provider| found.covers(provider))
        {
            self.show(&found, &query, cx);
            return;
        }
        self.load(id, track, cx);
    }

    fn hot_reload_if_changed(
        &mut self,
        id: &str,
        _track: &Track,
        query: &LyricsQuery,
        cx: &mut Context<Self>,
    ) {
        if self.task.is_some() {
            return;
        }
        let Some(local_provider) = self.providers.iter().find(|p| p.name() == LOCAL).cloned()
        else {
            return;
        };
        let Some(current_rev) = local_provider.revision(query) else {
            return;
        };
        if let Some(last_rev) = self.local_revision {
            if current_rev != last_rev {
                log::info!(
                    "lyrics: local file changed (mtime changed), hot-reloading local lyrics"
                );
                self.local_revision = Some(current_rev);
                self.reload_local_lyrics(id.to_owned(), query.clone(), cx);
            }
        } else {
            log::info!("lyrics: local file discovered, loading local lyrics");
            self.local_revision = Some(current_rev);
            self.reload_local_lyrics(id.to_owned(), query.clone(), cx);
        }
    }

    fn reload_local_lyrics(&mut self, id: String, query: LyricsQuery, cx: &mut Context<Self>) {
        let Some(local_provider) = self.providers.iter().find(|p| p.name() == LOCAL).cloned()
        else {
            return;
        };
        let settings = self.settings.read(cx);
        let priority = settings.lyrics_provider_priority();
        let io = self.io.clone();

        cx.spawn(async move |this, cx| {
            let search_query = query.clone();
            let worker = io.spawn(async move {
                local_provider
                    .search(&search_query)
                    .await
                    .ok()
                    .map(|mut hits| {
                        hits.retain(|hit| music::lyrics::matched(&search_query, hit));
                        hits
                    })
                    .unwrap_or_default()
            });
            let found = worker.await.unwrap_or_default();

            this.update(cx, |this, cx| {
                if this.following.as_deref() != Some(&id) {
                    return;
                }
                this.hits.retain(|hit| hit.source != LOCAL);
                this.hits.extend(found.clone());

                let ranking = query.clone();
                this.hits = ordered(&ranking, std::mem::take(&mut this.hits), &priority);

                if let Some(entry) = this.recent.iter_mut().find(|(held, _)| held == &id) {
                    entry.1.hits.retain(|hit| hit.source != LOCAL);
                    entry.1.hits.extend(found);
                }

                if !this.picked
                    && let Some(local_idx) = this.hits.iter().position(|hit| hit.source == LOCAL)
                    && (local_idx == 0 || music::is_local_id(&id))
                {
                    this.chosen = local_idx;
                } else if this.chosen >= this.hits.len() {
                    this.chosen = 0;
                }

                let instrumental = music::lyrics::instrumental(&ranking, &this.hits);
                this.state = state_for(&this.hits, instrumental);
                this.revision = this.revision.wrapping_add(1);
                this.refresh_code_sheet(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Puts what `found` holds from the enabled sources on screen as the settled answer.
    fn show(&mut self, found: &Found, query: &LyricsQuery, cx: &mut Context<Self>) {
        let settings = self.settings.read(cx);
        let hits: Vec<LyricsHit> = found
            .hits
            .iter()
            .filter(|hit| settings.lyrics_provider_enabled(hit.source))
            .cloned()
            .collect();
        let priority = settings.lyrics_provider_priority();
        let instrumental = music::lyrics::instrumental(query, &hits);
        self.task = None;
        self.settled = true;
        self.hits = ordered(query, hits, &priority);
        if let Some(local_idx) = self.hits.iter().position(|hit| hit.source == LOCAL) {
            self.chosen = local_idx;
        } else if self.chosen >= self.hits.len() {
            self.chosen = 0;
        }
        self.local_revision = self
            .providers
            .iter()
            .find(|p| p.name() == LOCAL)
            .and_then(|provider| provider.revision(query));
        self.state = state_for(&self.hits, instrumental);
        self.refresh_code_sheet(cx);
        cx.notify();
        self.prefetch(cx);
    }

    /// The answer held in memory for `id`, which becomes the most recently used.
    fn recall(&mut self, id: &str) -> Option<Found> {
        let index = self.recent.iter().position(|(held, _)| held == id)?;
        let entry = self.recent.remove(index)?;
        let found = entry.1.clone();
        self.recent.push_front(entry);
        Some(found)
    }

    fn recalls(&self, id: &str) -> bool {
        self.recent.iter().any(|(held, _)| held == id)
    }

    /// Holds `found` in memory as the newest answer, letting the oldest go past `RECENT`.
    fn hold(&mut self, id: String, found: Found) {
        self.recent.retain(|(held, _)| *held != id);
        self.recent.push_front((id, found));
        self.recent.truncate(RECENT);
    }

    /// Reads the answer stored for `id` off the main thread.
    fn stored(&self, id: &str, cx: &Context<Self>) -> Task<Option<Found>> {
        let key = self.key(id, cx);
        let known: Vec<&'static str> = self
            .providers
            .iter()
            .map(|provider| provider.name())
            .collect();
        let store = self.store.clone();
        cx.background_executor().spawn(async move {
            store
                .get(&key, &known)
                .map(|(hits, answered)| Found { hits, answered })
        })
    }

    /// One key per track. The stored answer covers every service that has replied, whichever
    /// are enabled now, and the selection is applied when it is shown.
    fn key(&self, id: &str, cx: &Context<Self>) -> String {
        match self.session.read(cx).slug_for(id) {
            Some(slug) => format!("{slug}:{id}:lyrics"),
            None => format!("{id}:lyrics"),
        }
    }

    /// The providers a lookup for `id` may ask. The file's own lyrics are read only for a local
    /// file, and the services only when its metadata may go online.
    fn asked(&self, id: &str, cx: &Context<Self>) -> Vec<Arc<dyn LyricsProvider>> {
        let online = self.online(id, cx);
        let reads_file = self.reads_file(id, cx);
        let settings = self.settings.read(cx);
        self.providers
            .iter()
            .filter(|provider| settings.lyrics_provider_enabled(provider.name()))
            .filter(|provider| match provider.name() == LOCAL {
                true => reads_file,
                false => online,
            })
            .cloned()
            .collect()
    }

    fn query(&self, track: &Track, id: &str, cx: &Context<Self>) -> LyricsQuery {
        let key = self.session.read(cx).slug_for(id).map(|provider| TrackKey {
            provider,
            id: id.to_owned(),
        });
        query_for(track, key)
    }

    /// Whether the services may be asked about this track, which a local file only allows when
    /// the user lets its metadata go online.
    fn online(&self, id: &str, cx: &Context<Self>) -> bool {
        !music::is_local_id(id) || self.settings.read(cx).lyrics_for_local_files()
    }

    fn reads_file(&self, _id: &str, cx: &Context<Self>) -> bool {
        self.settings.read(cx).lyrics_provider_enabled(LOCAL)
    }

    /// Ends a lookup's bookkeeping; true when it was for the track on screen.
    fn finished(&mut self, id: &str) -> bool {
        let current = self.following.as_deref() == Some(id);
        if current {
            self.task = None;
        }
        if self.ahead_of.as_deref() == Some(id) {
            self.ahead_of = None;
        }
        current
    }

    fn forget(&mut self, cx: &mut Context<Self>) {
        if self.following.is_none() {
            return;
        }
        self.local_revision = None;
        self.task = None;
        self.following = None;
        self.hits.clear();
        self.chosen = 0;
        self.picked = false;
        self.settled = false;
        self.revision = self.revision.wrapping_add(1);
        self.state = LyricsState::Idle;
        self.set_code_sheet(None);
        self.code_task = None;
        self.code_retry = None;
        self.code_job = None;
        cx.notify();
    }

    fn load(&mut self, id: String, track: Track, cx: &mut Context<Self>) {
        self.hits.clear();
        self.state = LyricsState::Loading;
        cx.notify();

        if self.ahead_of.as_deref() == Some(id.as_str()) && self.ahead.is_some() {
            self.task = self.ahead.take();
            self.ahead_of = None;
            return;
        }
        self.task = Some(self.fetch(id, track, cx));
    }

    fn prefetch(&mut self, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        let Some(track) = self.queue.read(cx).upcoming().next() else {
            return;
        };
        let Some(id) = track.id.as_deref().filter(|id| !music::is_station_id(id)) else {
            return;
        };
        if self.ahead_of.as_deref() == Some(id) || self.recalls(id) {
            return;
        }
        let (track, id) = (track.clone(), id.to_owned());
        self.ahead_of = Some(id.clone());
        self.ahead = Some(self.fetch(id, track, cx));
    }

    /// Looks a track up: in memory, then in the cache database, then with the providers. Only
    /// the services that have not answered for this track yet are asked, and a file's own lyrics
    /// are read again on every play. What the cache holds is shown alongside the new answers.
    fn fetch(&mut self, id: String, track: Track, cx: &mut Context<Self>) -> Task<()> {
        let settings = self.settings.read(cx);
        let priority = settings.lyrics_provider_priority();
        let enabled: Vec<&'static str> = self
            .providers
            .iter()
            .map(|provider| provider.name())
            .filter(|name| settings.lyrics_provider_enabled(name))
            .collect();
        let mut asked = self.asked(&id, cx);
        // Offline mode reads a file's own lyrics and what the cache kept, and asks no service.
        if crate::Network::offline(cx) {
            asked.retain(|provider| provider.name() == LOCAL);
        }
        let remembered = self.recall(&id);
        let stored = remembered.is_none().then(|| self.stored(&id, cx));
        let query = self.query(&track, &id, cx);
        let io = self.io.clone();
        cx.spawn(async move |this, cx| {
            let cached = match stored {
                Some(stored) => stored.await,
                None => remembered,
            };
            if let Some(found) = &cached {
                let held = found.clone();
                let id = id.clone();
                this.update(cx, |this, _| this.hold(id, held)).ok();
            }
            let cached = cached.unwrap_or_default();
            let providers: Vec<Arc<dyn LyricsProvider>> = asked
                .into_iter()
                .filter(|provider| !cached.covers(provider))
                .collect();
            if providers.is_empty() {
                this.update(cx, |this, cx| {
                    if this.finished(&id) {
                        log::debug!("lyrics: showing the stored answer");
                        this.show(&cached, &query, cx);
                    }
                })
                .ok();
                return;
            }

            // The cached hits from enabled sources go in first, as if they had just arrived.
            let held: Vec<LyricsHit> = cached
                .hits
                .iter()
                .filter(|hit| enabled.contains(&hit.source))
                .cloned()
                .collect();
            let (sender, mut incoming) = tokio::sync::mpsc::unbounded_channel();
            if !held.is_empty() {
                sender.send((None, held)).ok();
            }
            let mut pending: Vec<&'static str> =
                providers.iter().map(|provider| provider.name()).collect();
            let ranking = query.clone();
            let worker = io.spawn(async move { gather(providers, query, sender).await });
            let mut hits = Vec::new();
            let mut displayed: Option<LyricsHit> = None;
            let mut shown: Option<u8> = None;

            while let Some((from, mut found)) = incoming.recv().await {
                pending.retain(|name| Some(*name) != from);
                hits.append(&mut found);
                let ranked = ordered(&ranking, hits.clone(), &priority);
                let Some(best) = ranked.first().cloned() else {
                    continue;
                };
                let step = depth(&best.lyrics);
                if shown.is_none_or(|shown| step >= shown) {
                    shown = Some(step);
                    displayed = Some(best);
                }
                let waiting = displayed.as_ref().is_some_and(|displayed| {
                    let place = rank_in(&priority, displayed.source);
                    pending.iter().any(|name| rank_in(&priority, name) < place)
                });
                let anchor = displayed.clone();
                this.update(cx, |this, cx| {
                    if this.following.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    this.paint(ranked, anchor.as_ref(), waiting, cx);
                })
                .ok();
            }

            let answered = join(worker).await;

            this.update(cx, |this, cx| {
                let current = this.finished(&id);
                match answered {
                    Ok(answered) => {
                        crate::Network::reached(cx);
                        this.keep(id, cached, &hits, answered, cx);
                        if current {
                            let instrumental = music::lyrics::instrumental(&ranking, &hits);
                            let ranked = ordered(&ranking, hits, &priority);
                            this.settle(ranked, displayed.as_ref(), instrumental, cx);
                        }
                    }
                    Err(error) => {
                        log::warn!("lyrics: cannot look up {}: {error:#}", track.name);
                        let reason = crate::blamed(&error, cx);
                        if current {
                            this.state = LyricsState::Failed(reason);
                            cx.notify();
                        }
                    }
                }
            })
            .ok();
        })
    }

    /// Shows an answer that arrived while others are still being looked for.
    ///
    /// A word-by-word sheet goes up the moment it turns up. It settles the question unless
    /// `waiting` says a source the user prefers has not answered yet, which may still replace
    /// it with a word-by-word sheet of its own. Short of that, the first timed answer is put up
    /// and nothing replaces it until the search is over, and an untimed one is not shown at all
    /// while something better could still arrive.
    fn paint(
        &mut self,
        ranked: Vec<LyricsHit>,
        displayed: Option<&LyricsHit>,
        waiting: bool,
        cx: &mut Context<Self>,
    ) {
        if self.settled {
            return;
        }
        let kind = self
            .prospect(&ranked, displayed)
            .map(|hit| depth(&hit.lyrics));
        let worded = kind == Some(WORDED);
        if !worded && (!self.hits.is_empty() || kind != Some(TIMED)) {
            return;
        }
        match (worded, waiting) {
            (true, false) => {
                log::debug!("lyrics: settling on a word-by-word answer as it arrives");
                self.settled = true;
            }
            (true, true) => {
                log::debug!("lyrics: showing a word-by-word answer while preferred sources look")
            }
            (false, _) => {
                log::debug!("lyrics: showing the first timed answer while the rest arrive")
            }
        }
        self.apply(ranked, displayed, cx);
    }

    fn apply(
        &mut self,
        ranked: Vec<LyricsHit>,
        displayed: Option<&LyricsHit>,
        cx: &mut Context<Self>,
    ) {
        self.pin(ranked, displayed);
        if !self.hits.is_empty() {
            self.state = LyricsState::Ready;
        }
        self.refresh_code_sheet(cx);
        cx.notify();
    }

    /// The hit a ranking would put on screen.
    fn prospect<'a>(
        &'a self,
        ranked: &'a [LyricsHit],
        displayed: Option<&'a LyricsHit>,
    ) -> Option<&'a LyricsHit> {
        let anchor = match self.picked {
            true => self.hits.get(self.chosen),
            false => displayed,
        };
        anchor
            .and_then(|anchor| ranked.iter().find(|hit| same(hit, anchor)))
            .or_else(|| ranked.first())
    }

    /// Adds what the services said in this lookup to the track's answer and saves it when one of
    /// them replied for the first time. A service that failed stays out of `answered`, so the
    /// next lookup asks it again.
    fn keep(
        &mut self,
        id: String,
        mut found: Found,
        hits: &[LyricsHit],
        answered: Vec<&'static str>,
        cx: &mut Context<Self>,
    ) {
        // A file's own lyrics are read again on every play, so they are never kept.
        if !self.online(&id, cx) {
            return;
        }
        let fresh: Vec<&'static str> = answered
            .into_iter()
            .filter(|name| *name != LOCAL && !found.answered.contains(name))
            .collect();
        if !fresh.is_empty() {
            found.hits.extend(
                hits.iter()
                    .filter(|hit| fresh.contains(&hit.source))
                    .cloned(),
            );
            found.answered.extend(fresh);
            if !found.hits.is_empty() {
                let key = self.key(&id, cx);
                self.unsaved
                    .push(Sheets::unsaved(key, &found.hits, &found.answered));
                self.schedule_save(cx);
            }
        }
        self.hold(id, found);
    }

    /// Puts up the answer once every source has replied. Unless a word-by-word sheet already
    /// settled the question, this is the best there is and nothing may replace it afterwards.
    fn settle(
        &mut self,
        ranked: Vec<LyricsHit>,
        displayed: Option<&LyricsHit>,
        instrumental: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.settled {
            log::debug!("lyrics: settling on the best answer");
            self.settled = true;
            self.pin(ranked, displayed);
            self.state = state_for(&self.hits, instrumental);
            if let Some(id) = self.following.clone()
                && let Some(track) = self.playback.read(cx).shown_track(cx)
            {
                let query = self.query(&track, &id, cx);
                self.local_revision = self
                    .providers
                    .iter()
                    .find(|p| p.name() == LOCAL)
                    .and_then(|provider| provider.revision(&query));
            }
        }
        self.refresh_code_sheet(cx);
        cx.notify();
        self.prefetch(cx);
    }

    fn pin(&mut self, ranked: Vec<LyricsHit>, displayed: Option<&LyricsHit>) {
        let anchor = match self.picked {
            true => self.hits.get(self.chosen).cloned(),
            false => displayed.cloned(),
        };
        let before = self.current().map(|hit| hit.lyrics.clone());
        let mut hits = ranked;
        let held = keep_displayed_first(&mut hits, anchor.as_ref());
        self.hits = hits;
        self.chosen = 0;
        self.picked &= held;
        if before.as_ref() != self.current().map(|hit| &hit.lyrics) {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn sync_code_settings(&mut self, cx: &mut Context<Self>) {
        let settings = self.settings.read(cx);
        let current = (
            settings.code_lyrics(),
            settings.code_lyrics_dialect(),
            settings
                .romanized_lyrics()
                .then(|| settings.romanization_scripts()),
        );
        if current != self.code_settings {
            self.code_settings = current;
            self.refresh_code_sheet(cx);
            cx.notify();
        }
    }

    fn set_code_sheet(&mut self, sheet: Option<ActiveCodeSheet>) {
        if self.code_sheet != sheet {
            self.code_sheet = sheet;
            self.code_revision = self.code_revision.wrapping_add(1);
        }
    }

    fn schedule_code_retry(&mut self, cx: &mut Context<Self>) {
        self.code_retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CODE_AI_COOLDOWN).await;
            let _ = this.update(cx, |this, cx| {
                this.code_retry = None;
                this.refresh_code_sheet(cx);
                cx.notify();
            });
        }));
    }

    fn refresh_code_sheet(&mut self, cx: &mut Context<Self>) {
        let (enabled, dialect, scripts) = {
            let settings = self.settings.read(cx);
            (
                settings.code_lyrics(),
                settings.code_lyrics_dialect(),
                settings
                    .romanized_lyrics()
                    .then(|| settings.romanization_scripts()),
            )
        };
        if !enabled || self.state != LyricsState::Ready {
            self.set_code_sheet(None);
            self.code_task = None;
            self.code_retry = None;
            self.code_job = None;
            return;
        }
        let (Some(id), Some(hit)) = (self.following.clone(), self.current().cloned()) else {
            self.set_code_sheet(None);
            self.code_task = None;
            self.code_retry = None;
            self.code_job = None;
            return;
        };

        let (lines, backing, uses_romanized) = extract_source_lines(&hit.lyrics, scripts);
        if lines.is_empty() {
            self.set_code_sheet(None);
            self.code_task = None;
            self.code_retry = None;
            self.code_job = None;
            return;
        }

        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let fp = code::fingerprint(&refs);
        let key = self.key(&id, cx);
        let job = (key.clone(), dialect, fp);
        let network_offline = crate::Network::offline(cx);
        let offline_blocked = network_offline && self.ai_config.preset != music::AiPreset::Ollama;
        let ai_eligible =
            self.ai_config.is_configured() && !offline_blocked && !self.code_rate_limited();

        let same_sheet = self.code_sheet.as_ref().is_some_and(|existing| {
            existing.track_key == key
                && existing.dialect == dialect
                && existing.fingerprint == fp
                && existing.uses_romanized == uses_romanized
        });
        if same_sheet
            && (self
                .code_sheet
                .as_ref()
                .is_some_and(|existing| existing.origin == CodeOrigin::Ai)
                || !ai_eligible
                || self.code_job.as_ref() == Some(&job))
        {
            return;
        }

        let (header, footer) = code::starter_pack(&hit.title, &hit.artist, dialect);
        let interlude = code::interlude_line(dialect);
        let header: Arc<[CodeLine]> = Arc::from(header);
        if !same_sheet {
            let heuristic = code::rewrite_heuristic(&refs, &backing, dialect);
            self.set_code_sheet(Some(ActiveCodeSheet {
                track_key: key.clone(),
                fingerprint: fp,
                dialect,
                origin: CodeOrigin::RuleBased,
                uses_romanized,
                header: header.clone(),
                lines: Arc::from(heuristic.lines),
                interlude: interlude.clone(),
                footer: footer.clone(),
            }));
        }

        if self.code_job.as_ref() == Some(&job) {
            return;
        }
        self.code_job = Some(job.clone());

        let cache = self.store.cache().clone();
        let cache_dialect = format!("{}:v8", dialect.id());
        let io = self.io.clone();
        let config = self.ai_config.clone();
        let network_offline = crate::Network::offline(cx);
        let cooldown = self.code_cooldown_until;
        let track_title = hit.title.clone();
        let track_artist = hit.artist.clone();

        self.code_task = Some(cx.spawn(async move |this, cx| {
            let read_cache = cache.clone();
            let cache_key = key.clone();
            let read_dialect = cache_dialect.clone();
            let cached = io
                .spawn(async move {
                    tokio::task::spawn_blocking(move || {
                        read_cache.code_lyrics(&cache_key, &read_dialect, fp)
                    })
                    .await
                    .ok()
                    .and_then(|res| res.ok())
                    .flatten()
                })
                .await
                .ok()
                .flatten();

            if let Some(json) = cached
                && let Ok(cached_lines) = serde_json::from_str::<Vec<String>>(&json)
                && cached_lines.len() == lines.len()
            {
                let tokens = code::tokenize_lines(&cached_lines, dialect, &backing);
                let _ = this.update(cx, |this, cx| {
                    if this.code_job.as_ref() == Some(&job) {
                        this.set_code_sheet(Some(ActiveCodeSheet {
                            track_key: key,
                            fingerprint: fp,
                            dialect,
                            origin: CodeOrigin::Ai,
                            uses_romanized,
                            header,
                            lines: Arc::from(tokens),
                            interlude,
                            footer,
                        }));
                        this.code_job = None;
                        this.code_task = None;
                        this.code_retry = None;
                        cx.notify();
                    }
                });
                return;
            }

            let offline_blocked = network_offline && config.preset != music::AiPreset::Ollama;
            if !config.is_configured()
                || offline_blocked
                || cooldown.is_some_and(|until| Instant::now() < until)
            {
                let _ = this.update(cx, |this, cx| {
                    if this.code_job.as_ref() == Some(&job) {
                        this.code_job = None;
                        this.code_task = None;
                        cx.notify();
                    }
                });
                return;
            }

            let _ = io
                .spawn(async move {
                    tokio::time::sleep(CODE_AI_DEBOUNCE).await;
                })
                .await;

            let still_active = this
                .update(cx, |this, _| this.code_job.as_ref() == Some(&job))
                .unwrap_or(false);
            if !still_active {
                return;
            }

            let ai_lines_owned = lines.clone();
            let ai_backing = backing.clone();
            let ai_res = io
                .spawn(async move {
                    let refs: Vec<&str> = ai_lines_owned.iter().map(String::as_str).collect();
                    code_ai::rewrite(
                        &config,
                        &track_title,
                        &track_artist,
                        &refs,
                        &ai_backing,
                        dialect,
                    )
                    .await
                })
                .await;

            let answer = match ai_res {
                Ok(res) => res,
                Err(error) => {
                    log::warn!("code-ai: worker join error: {error}");
                    let _ = this.update(cx, |this, _| {
                        if this.code_job.as_ref() == Some(&job) {
                            this.code_job = None;
                            this.code_task = None;
                        }
                    });
                    return;
                }
            };

            match answer {
                Ok(rewritten) => {
                    let tokens = code::tokenize_lines(&rewritten, dialect, &backing);
                    if let Ok(encoded) = serde_json::to_string(&rewritten) {
                        let save_cache = cache.clone();
                        let save_key = key.clone();
                        let stored_at = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        io.spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                save_cache.keep_code_lyrics(
                                    &save_key,
                                    &cache_dialect,
                                    fp,
                                    stored_at,
                                    &encoded,
                                    CODE_CACHE_CAPACITY,
                                )
                            })
                            .await;
                        });
                    }
                    let _ = this.update(cx, |this, cx| {
                        if this.code_job.as_ref() == Some(&job) {
                            this.set_code_sheet(Some(ActiveCodeSheet {
                                track_key: key,
                                fingerprint: fp,
                                dialect,
                                origin: CodeOrigin::Ai,
                                uses_romanized,
                                header,
                                lines: Arc::from(tokens),
                                interlude,
                                footer,
                            }));
                            this.code_job = None;
                            this.code_task = None;
                            this.code_retry = None;
                            cx.notify();
                        }
                    });
                }
                Err(error) => {
                    let limited = RateLimited::in_error(&error);
                    if limited {
                        log::warn!("code-ai: rate limited, cooling down with offline heuristic");
                    } else {
                        log::warn!("code-ai: fallback to heuristic: {error:#}");
                    }
                    let _ = this.update(cx, |this, cx| {
                        if limited {
                            this.code_cooldown_until = Some(Instant::now() + CODE_AI_COOLDOWN);
                            this.schedule_code_retry(cx);
                        }
                        if this.code_job.as_ref() == Some(&job) {
                            this.code_job = None;
                            this.code_task = None;
                        }
                        cx.notify();
                    });
                }
            }
        }));
    }

    /// Writes the unsaved answers once lookups have gone quiet for `SAVE_DELAY`. A write that
    /// has begun always finishes, even when another answer reschedules the save.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let Ok((store, unsaved)) = this.update(cx, |this, _| {
                (this.store.clone(), std::mem::take(&mut this.unsaved))
            }) else {
                return;
            };
            cx.background_executor()
                .spawn(async move { store.save(unsaved) })
                .detach();
        }));
    }
}

/// What a sheet is worth: word-by-word beats timed, timed beats untimed.
const WORDED: u8 = 3;
const TIMED: u8 = 2;

fn depth(lyrics: &Sheet) -> u8 {
    match (lyrics.worded(), lyrics.synced()) {
        (true, _) => WORDED,
        (false, true) => TIMED,
        (false, false) => 1,
    }
}

fn keep_displayed_first(hits: &mut Vec<LyricsHit>, displayed: Option<&LyricsHit>) -> bool {
    let Some(index) =
        displayed.and_then(|displayed| hits.iter().position(|hit| same(hit, displayed)))
    else {
        return false;
    };
    let displayed = hits.remove(index);
    hits.insert(0, displayed);
    true
}

fn same(left: &LyricsHit, right: &LyricsHit) -> bool {
    left.source == right.source
        && left.title == right.title
        && left.artist == right.artist
        && left.album == right.album
        && left.duration == right.duration
        && left.lyrics.worded() == right.lyrics.worded()
}

fn ordered(query: &LyricsQuery, hits: Vec<LyricsHit>, priority: &[String]) -> Vec<LyricsHit> {
    let mut ranked = music::lyrics::rank_with_priority(query, hits, priority);
    music::lyrics::reshape(&mut ranked);
    ranked
}

/// Hits sent to a lookup, with the provider that has now answered. Hits held from an earlier
/// lookup come with no provider.
type Reply = (Option<&'static str>, Vec<LyricsHit>);

/// Where `source` stands in the user's priority. Sources missing from it come last.
fn rank_in(priority: &[String], source: &str) -> usize {
    priority
        .iter()
        .position(|name| name == source)
        .unwrap_or(priority.len())
}

/// What the services have said about one track: every hit matched to it, unranked and from every
/// source, and the services that replied. The selection is applied when it is shown.
#[derive(Clone, Default)]
struct Found {
    hits: Vec<LyricsHit>,
    answered: Vec<&'static str>,
}

impl Found {
    /// Whether `provider` has nothing left to say. A file's own lyrics are never covered, since
    /// they are read again on every play.
    fn covers(&self, provider: &Arc<dyn LyricsProvider>) -> bool {
        provider.name() != LOCAL && self.answered.contains(&provider.name())
    }
}

fn state_for(hits: &[LyricsHit], instrumental: bool) -> LyricsState {
    match (hits.is_empty(), instrumental) {
        (false, _) => LyricsState::Ready,
        (true, true) => LyricsState::Instrumental,
        (true, false) => LyricsState::Missing,
    }
}

fn query_for(track: &Track, key: Option<TrackKey>) -> LyricsQuery {
    LyricsQuery {
        title: track.name.clone(),
        artist: track.artists.clone(),
        album: (!track.album.is_empty()).then(|| track.album.clone()),
        duration: track.duration,
        track: key,
    }
}

/// Asks every provider at once and sends each one's name and hits for the queried track as
/// they arrive. A provider that fails sends its name with no hits, so the receiver knows it is
/// done. Returns the providers that replied, leaving out any that failed.
async fn gather(
    providers: Vec<Arc<dyn LyricsProvider>>,
    query: LyricsQuery,
    sender: tokio::sync::mpsc::UnboundedSender<Reply>,
) -> anyhow::Result<Vec<&'static str>> {
    let mut tasks = JoinSet::new();
    for provider in providers {
        let query = query.clone();
        tasks.spawn(async move {
            let name = provider.name();
            let mut found = provider
                .search(&query)
                .await
                .inspect_err(|error| log::warn!("lyrics: {name} did not answer: {error:#}"))
                .ok()
                .map(|mut found| {
                    // Hits for another track are dropped here, before the lookup holds and
                    // copies them.
                    found.retain(|hit| music::lyrics::matched(&query, hit));
                    found
                });
            if found.as_ref().map_or(true, |v| v.is_empty()) && name != music::lyrics::LOCAL {
                let primary = primary_artist(&query.artist);
                let title_candidates = music::lyrics::search_titles(&query.title);

                let mut fallbacks = Vec::new();
                if let Some(primary) = primary {
                    let mut q = query.clone();
                    q.artist = primary.to_string();
                    fallbacks.push(q);
                }
                for title in title_candidates {
                    if let Some(primary) = primary {
                        let mut q = query.clone();
                        q.title = title.clone();
                        q.artist = primary.to_string();
                        fallbacks.push(q);
                    }
                    let mut q = query.clone();
                    q.title = title;
                    fallbacks.push(q);
                }

                for fallback in fallbacks {
                    if let Ok(mut hits) = provider.search(&fallback).await {
                        hits.retain(|hit| {
                            music::lyrics::matched(&query, hit)
                                || music::lyrics::matched(&fallback, hit)
                        });
                        if !hits.is_empty() {
                            found = Some(hits);
                            break;
                        }
                    }
                }
            }
            (name, found)
        });
    }
    let mut answered = Vec::new();
    while !tasks.is_empty() {
        tokio::select! {
            // Dropping the foreground lookup (including on a provider change) must also
            // stop its network requests. Dropping this JoinSet aborts the remaining tasks.
            _ = sender.closed() => break,
            found = tasks.join_next() => {
                if let Some(Ok((name, found))) = found {
                    if found.is_some() {
                        answered.push(name);
                    }
                    sender.send((Some(name), found.unwrap_or_default())).ok();
                }
            }
        }
    }
    Ok(answered)
}

/// Converts a sheet's primary lines into `(raw_text, is_counter_voice)` pairs preserving indices.
fn extract_source_lines(
    lyrics: &Sheet,
    scripts: Option<RomanizationScripts>,
) -> (Vec<String>, Vec<bool>, bool) {
    match lyrics {
        Sheet::Synced { lines } => {
            let mut uses_romanized = false;
            let (texts, backing): (Vec<String>, Vec<bool>) = lines
                .iter()
                .map(|line| {
                    let romanized = scripts.and_then(|scripts| {
                        let r = line.romanized.as_ref()?;
                        (scripts.contains(r.writing_system) && !r.text.trim().is_empty())
                            .then(|| r.text.trim().to_owned())
                    });
                    let text = match romanized {
                        Some(rom) => {
                            uses_romanized = true;
                            rom
                        }
                        None => line.text.clone(),
                    };
                    let trimmed = text.trim();
                    let paren_backing = trimmed.starts_with('(') && trimmed.ends_with(')');
                    (text, paren_backing)
                })
                .unzip();
            (texts, backing, uses_romanized)
        }
        Sheet::Plain { text, romanized } => {
            let raw_lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
            if let Some(rom) = romanized.as_ref().filter(|r| {
                scripts.is_some_and(|s| s.contains(r.writing_system)) && !r.text.trim().is_empty()
            }) {
                let rom_lines: Vec<String> = rom.text.lines().map(ToOwned::to_owned).collect();
                if rom_lines.len() == raw_lines.len() {
                    let backing = vec![false; rom_lines.len()];
                    return (rom_lines, backing, true);
                }
            }
            let backing = vec![false; raw_lines.len()];
            (raw_lines, backing, false)
        }
    }
}

fn primary_artist(artist: &str) -> Option<&str> {
    for sep in [
        ",", "/", ";", " feat. ", " ft. ", " feat ", " ft ", " & ", "、", "・",
    ] {
        if let Some((first, _)) = artist.split_once(sep) {
            let trimmed = first.trim();
            if !trimmed.is_empty() && trimmed != artist {
                return Some(trimmed);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{Lyrics as Sheet, LyricsHit, LyricsLine, LyricsWord, Voice};

    use super::keep_displayed_first;

    fn hit(source: &'static str, lyrics: Sheet) -> LyricsHit {
        LyricsHit {
            source,
            trust: 0,
            lyrics,
            instrumental: false,
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            album: None,
            duration: None,
            writers: Vec::new(),
        }
    }

    #[test]
    fn a_displayed_karaoke_result_stays_selected_after_final_ranking() {
        let plain = hit("plain", Sheet::plain("line"));
        let displayed = hit(
            "karaoke",
            Sheet::Synced {
                lines: vec![LyricsLine {
                    start: Duration::ZERO,
                    end: Some(Duration::from_secs(1)),
                    text: "line".to_owned(),
                    romanized: None,
                    words: Some(vec![LyricsWord {
                        start: Duration::ZERO,
                        end: Duration::from_secs(1),
                        text: "line".to_owned(),
                    }]),
                    secondary: Vec::new(),
                    voice: Voice::Lead,
                }]
                .into(),
            },
        );
        let mut final_ranking = vec![plain, displayed.clone()];

        keep_displayed_first(&mut final_ranking, Some(&displayed));

        assert_eq!(final_ranking.first(), Some(&displayed));
    }
}
