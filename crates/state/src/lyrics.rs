use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{App, Context, Entity, Task};
use music::lyrics::LOCAL;
use music::lyrics::code::{self, CodeDialect, CodeLine, CodeOrigin};
use music::lyrics::code_ai::{self, AiConfig, RateLimited};
use music::lyrics::romanize::{Romanizer, Scripts};
use music::{
    Lyrics as Sheet, LyricsHit, LyricsProvider, LyricsQuery, Track, TrackKey, WritingSystem,
};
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
const CODE_AI_DEBOUNCE: Duration = Duration::from_millis(1200);
const CODE_AI_COOLDOWN: Duration = Duration::from_secs(15);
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
    /// The query that the currently followed answer was ranked for.
    following_query: Option<LyricsQuery>,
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
    /// The writing systems the listener reads romanized. Sheets are romanized in these when they
    /// are ranked for the screen, and turning one on romanizes the sheets on screen again.
    scripts: Scripts,
    playback: Entity<Playback>,
    queue: Entity<Queue>,
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    io: Io,
    task: Option<Task<()>>,
    ahead: Option<Task<()>>,
    ahead_of: Option<String>,
    /// Rankings being made off the main thread for answers held in memory, by track and stamp.
    preparing: Vec<(String, u64, Task<()>)>,
    romanizing: Option<Task<()>>,
    /// The stamp last given to an answer held in memory, which tells a ranking made ahead of it
    /// apart from one of an answer it replaced.
    stamp: u64,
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
            let scripts = scripts_of(settings);
            let turned_on = !this.scripts.covers(scripts);
            this.scripts = scripts;
            if enabled == this.enabled_providers && priority == this.priority {
                if turned_on {
                    this.reromanize(cx);
                }
                return;
            }
            this.enabled_providers = enabled.to_vec();
            this.priority = priority;
            this.task = None;
            this.ahead = None;
            this.ahead_of = None;
            this.preparing.clear();
            this.forget(cx);
            this.follow(cx);
        })
        .detach();
        let enabled_providers = settings.read(cx).lyrics_providers().to_vec();
        let priority = settings.read(cx).lyrics_provider_priority();
        let scripts = scripts_of(settings.read(cx));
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
            following_query: None,
            recent: VecDeque::new(),
            store,
            unsaved: Vec::new(),
            providers,
            enabled_providers,
            priority,
            scripts,
            playback,
            queue,
            session,
            settings,
            io,
            task: None,
            ahead: None,
            ahead_of: None,
            preparing: Vec::new(),
            romanizing: None,
            stamp: 0,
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
        // playback ticks twice a second, almost always with the same track
        if self.still_following(cx) {
            if let Some(id) = self.following.clone()
                && let Some(query) = self.following_query.clone()
            {
                self.hot_reload_if_changed(&id, &query, cx);
            }
            return;
        }
        let shown = self.playback.read(cx).shown_track(cx);
        let Some(track) = shown.as_ref() else {
            return self.forget(cx);
        };
        let Some(id) = track.id.as_deref().filter(|id| !music::is_station_id(id)) else {
            return self.forget(cx);
        };
        let query = self.query(track, id, cx);
        if self.following.as_deref() == Some(id) {
            if self
                .following_query
                .as_ref()
                .is_some_and(|following| following.asks_same(&query))
            {
                self.hot_reload_if_changed(id, &query, cx);
                return;
            }
            self.task = None;
        }
        self.local_revision = None;
        let (track, id) = (track.clone(), id.to_owned());
        self.following = Some(id.clone());
        self.following_query = Some(query.clone());
        self.chosen = 0;
        self.picked = false;
        self.settled = false;
        self.revision = self.revision.wrapping_add(1);

        // A file's own lyrics are never cached, so an edit to its tags shows on the next play.
        if !self.reads_file(&id, cx)
            && let Some(found) = self.recall(&id)
        {
            let covered = self
                .asked(&id, cx)
                .iter()
                .all(|provider| found.covers(provider));
            let ahead = match self.ahead_of.as_deref() == Some(id.as_str()) {
                true => {
                    self.ahead_of = None;
                    self.ahead.take()
                }
                false => None,
            };
            self.show(&id, &found, &query, cx);
            // A source that has not answered yet, such as one that failed last time, is asked
            // again behind the held answer, which stays up unless that source beats it. The
            // lookup ranks the held answer along with what arrives, so it takes over from a
            // ranking `show` started.
            if !covered {
                self.settled = false;
                self.task = Some(ahead.unwrap_or_else(|| self.fetch(id, track, cx)));
            }
            return;
        }
        self.load(id, track, cx);
    }

    /// Checks the local track against the current query without cloning it. Steered tracks
    /// return false so [`Self::follow`] can compare their snapshots.
    fn still_following(&self, cx: &App) -> bool {
        let (Some(following), Some(query)) =
            (self.following.as_deref(), self.following_query.as_ref())
        else {
            return false;
        };
        let playback = self.playback.read(cx);
        if playback.steered(cx).is_some() {
            return false;
        }
        let Some(track) = playback.track() else {
            return false;
        };
        track
            .id
            .as_deref()
            .is_some_and(|id| !music::is_station_id(id) && id == following)
            && asks(
                query,
                track,
                self.session.read(cx).slug_for(following),
                following,
            )
    }

    fn hot_reload_if_changed(&mut self, id: &str, query: &LyricsQuery, cx: &mut Context<Self>) {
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
        let scripts = scripts_of(settings);
        let io = self.io.clone();

        cx.spawn(async move |this, cx| {
            let search_query = query.clone();
            let worker = io.spawn(async move {
                local_provider
                    .search(&search_query)
                    .await
                    .ok()
                    .map(|mut hits| {
                        hits.retain(|hit| {
                            (hit.title == search_query.title && hit.artist == search_query.artist)
                                || music::lyrics::matched(&search_query, hit)
                        });
                        hits
                    })
                    .unwrap_or_default()
            });
            let found = worker.await.unwrap_or_default();

            this.update(cx, |this, cx| {
                if this.following.as_deref() != Some(&id) {
                    return;
                }
                let previous_pick = this
                    .picked
                    .then(|| this.hits.get(this.chosen).cloned())
                    .flatten();
                this.hits.retain(|hit| hit.source != LOCAL);
                this.hits.extend(found.clone());

                let ranking = query.clone();
                let mut romanizer = Romanizer::new(scripts);
                this.hits = ordered_with_romanizer(
                    &ranking,
                    std::mem::take(&mut this.hits),
                    &priority,
                    &mut romanizer,
                );

                if let Some(entry) = this.recent.iter_mut().find(|(held, _)| held == &id) {
                    entry.1.hits.retain(|hit| hit.source != LOCAL);
                    entry.1.hits.extend(found);
                    entry.1.shown = None;
                    this.stamp += 1;
                    entry.1.stamp = this.stamp;
                }
                this.preparing.retain(|(held, _, _)| held != &id);

                if !this.picked
                    && let Some(local_idx) = this.hits.iter().position(|hit| hit.source == LOCAL)
                    && (local_idx == 0 || music::is_local_id(&id))
                {
                    this.chosen = local_idx;
                } else if let Some(anchor) = previous_pick.as_ref()
                    && let Some(idx) = this.hits.iter().position(|hit| same(hit, anchor))
                {
                    this.chosen = idx;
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

    /// Puts the held answer on screen as ranked for the current settings. Without that ranking
    /// it ranks one off the main thread and keeps a ranking of the same sources up meanwhile.
    fn show(&mut self, id: &str, found: &Found, query: &LyricsQuery, cx: &mut Context<Self>) {
        let ranking = self.ranking(query.clone());
        if let Some(shown) = found.shown.as_ref().filter(|shown| {
            shown.ranking.query.asks_same(&ranking.query)
                && shown.ranking.enabled == ranking.enabled
        }) {
            if shown.ranking.ranks_like(&ranking) {
                log::debug!("lyrics: showing the answer ranked ahead");
                return self.put(shown, query, cx);
            }
            self.hits = shown.hits.clone();
            self.state = state_for(&self.hits, shown.instrumental);
        } else {
            self.hits.clear();
            self.state = LyricsState::Loading;
        }
        cx.notify();
        let (hits, stamp, id, query) = (
            found.hits.clone(),
            found.stamp,
            id.to_owned(),
            query.clone(),
        );
        self.task = Some(cx.spawn(async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move { Arc::new(ranking.show(&hits)) })
                .await;
            this.update(cx, |this, cx| {
                this.remember(&id, stamp, shown.clone());
                if this.finished(&id) {
                    this.put(&shown, &query, cx);
                }
            })
            .ok();
        }));
    }

    /// Puts a settled ranking on screen.
    fn put(&mut self, shown: &Shown, query: &LyricsQuery, cx: &mut Context<Self>) {
        self.task = None;
        self.settled = true;
        self.pin(shown.hits.clone(), None);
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
        self.state = state_for(&self.hits, shown.instrumental);
        self.refresh_code_sheet(cx);
        cx.notify();
        self.catch_up(shown.ranking.scripts, cx);
        self.prefetch(cx);
    }

    /// Ranks the answer held for `id` off the main thread and keeps the ranking with it, so the
    /// track shows its lyrics the moment it starts, whether it comes up next or is played again.
    fn prepare(&mut self, id: &str, query: &LyricsQuery, cx: &mut Context<Self>) {
        let ranking = self.ranking(query.clone());
        let Some((_, found)) = self.recent.iter().find(|(held, _)| held == id) else {
            return;
        };
        let stamp = found.stamp;
        let ranked = found
            .shown
            .as_ref()
            .is_some_and(|shown| shown.ranking.ranks_like(&ranking));
        let ranking_now = self
            .preparing
            .iter()
            .any(|(held, at, _)| held == id && *at == stamp);
        if ranked || ranking_now {
            return;
        }
        let (hits, key) = (found.hits.clone(), id.to_owned());
        let task = cx.spawn(async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move { Arc::new(ranking.show(&hits)) })
                .await;
            this.update(cx, |this, _| {
                this.preparing
                    .retain(|(held, at, _)| *held != key || *at != stamp);
                this.remember(&key, stamp, shown);
            })
            .ok();
        });
        self.preparing.push((id.to_owned(), stamp, task));
    }

    /// Keeps a ranking with the answer held for `id`, unless another answer took its place.
    fn remember(&mut self, id: &str, stamp: u64, shown: Arc<Shown>) {
        if let Some((_, found)) = self
            .recent
            .iter_mut()
            .find(|(held, found)| held == id && found.stamp == stamp)
        {
            found.shown = Some(shown);
        }
    }

    /// What a ranking for the screen is made with now, for `query`: the settings this entity
    /// follows, which its settings observer keeps current.
    fn ranking(&self, query: LyricsQuery) -> Ranking {
        Ranking {
            query,
            enabled: self.enabled_providers.clone(),
            priority: self.priority.clone(),
            scripts: self.scripts,
        }
    }

    /// Whether `ranking` is what [`Self::ranking`] makes now for `track` under `id`, compared
    /// field by field instead of built.
    fn ranks_now(&self, ranking: &Ranking, track: &Track, id: &str, cx: &App) -> bool {
        ranking.enabled == self.enabled_providers
            && ranking.priority == self.priority
            && ranking.scripts == self.scripts
            && asks(
                &ranking.query,
                track,
                self.session.read(cx).slug_for(id),
                id,
            )
    }

    /// Romanizes the sheets on screen again when they were ranked for fewer scripts than the
    /// listener reads now, which happens when one is turned on while they are ranked.
    fn catch_up(&mut self, romanized: Scripts, cx: &mut Context<Self>) {
        if !romanized.covers(self.scripts) {
            self.reromanize(cx);
        }
    }

    /// Romanizes the current sheets in the background. Applies the result only when the same
    /// sheets are still on screen and at least one gained a romanization.
    fn reromanize(&mut self, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        let shown = self.hits.clone();
        let mut hits = shown.clone();
        let scripts = self.scripts;
        self.romanizing = Some(cx.spawn(async move |this, cx| {
            let hits = cx
                .background_executor()
                .spawn(async move {
                    Romanizer::new(scripts).hits(&mut hits);
                    hits
                })
                .await;
            this.update(cx, |this, cx| {
                let current = this.hits.len() == shown.len()
                    && this
                        .hits
                        .iter()
                        .zip(&shown)
                        .all(|(now, then)| unchanged(&now.lyrics, &then.lyrics));
                // a script turned on that no sheet on screen is written in changes nothing, and
                // must not put the sheet up again
                let fresh = hits
                    .iter()
                    .zip(&shown)
                    .any(|(romanized, then)| !unchanged(&romanized.lyrics, &then.lyrics));
                if !current || !fresh {
                    return;
                }
                for (now, romanized) in this.hits.iter_mut().zip(hits) {
                    now.lyrics = romanized.lyrics;
                }
                this.revision = this.revision.wrapping_add(1);
                this.refresh_code_sheet(cx);
                cx.notify();
            })
            .ok();
        }));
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

    /// Holds `found` in memory as the newest answer, letting the oldest go past `RECENT`, and
    /// returns the stamp it is held under.
    fn hold(&mut self, id: String, mut found: Found) -> u64 {
        self.stamp += 1;
        found.stamp = self.stamp;
        self.recent.retain(|(held, _)| *held != id);
        self.recent.push_front((id, found));
        self.recent.truncate(RECENT);
        self.stamp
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
            store.get(&key, &known).map(|(hits, answered)| Found {
                hits,
                answered,
                stamp: 0,
                shown: None,
            })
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

    fn reads_file(&self, _id: &str, cx: &App) -> bool {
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
        self.following_query = None;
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
        if self.task.is_some() || self.ahead_settled(cx) {
            return;
        }
        let Some(track) = self.queue.read(cx).upcoming().next().cloned() else {
            return;
        };
        let Some(id) = track.id.clone().filter(|id| !music::is_station_id(id)) else {
            return;
        };
        if self.ahead_of.as_deref() == Some(&id) {
            return;
        }
        if self.recalls(&id) {
            // an answer held from an earlier play is ranked ahead like one looked up for it,
            // except a file's own lyrics, which are read again on every play
            if !self.reads_file(&id, cx) {
                let query = self.query(&track, &id, cx);
                self.prepare(&id, &query, cx);
            }
            return;
        }
        self.ahead_of = Some(id.clone());
        self.ahead = Some(self.fetch(id, track, cx));
    }

    /// Checks the local queue for an upcoming track that still needs a lookup or ranking.
    /// Steered queues return false so [`Self::prefetch`] can read their snapshots.
    fn ahead_settled(&self, cx: &App) -> bool {
        if self.playback.read(cx).steered(cx).is_some() {
            return false;
        }
        let Some(track) = self.queue.read(cx).upcoming().next() else {
            return true;
        };
        let Some(id) = track.id.as_deref().filter(|id| !music::is_station_id(id)) else {
            return true;
        };
        self.ahead_of.as_deref().is_some_and(|ahead| id == ahead)
            || self.recent.iter().any(|(held, found)| {
                id == held
                    && (found
                        .shown
                        .as_ref()
                        .is_some_and(|shown| self.ranks_now(&shown.ranking, track, held, cx))
                        || self.reads_file(held, cx)
                        || self
                            .preparing
                            .iter()
                            .any(|(at, stamp, _)| at == held && *stamp == found.stamp))
            })
    }

    /// Looks in memory and on disk before asking providers for missing answers or fresh file
    /// tags. Ranks cached and incoming sheets together in the background as replies arrive.
    fn fetch(&mut self, id: String, track: Track, cx: &mut Context<Self>) -> Task<()> {
        let settings = self.settings.read(cx);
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
        let ranking = Arc::new(self.ranking(query.clone()));
        let io = self.io.clone();
        cx.spawn(async move |this, cx| {
            let mut cached = match stored {
                Some(stored) => stored.await,
                None => remembered,
            };
            if let Some(found) = cached.as_mut() {
                let (held, id, query) = (found.clone(), id.clone(), query.clone());
                // the copy shown below has to carry the stamp, so its ranking is kept with it
                let stamp = this.update(cx, |this, cx| {
                    let stamp = this.hold(id.clone(), held);
                    // An answer read ahead of its song is ranked for the screen at once, so a
                    // skip to it finds it ready while a source is still being asked.
                    if this.following.as_deref() != Some(id.as_str()) {
                        this.prepare(&id, &query, cx);
                    }
                    stamp
                });
                if let Ok(stamp) = stamp {
                    found.stamp = stamp;
                }
            }
            let cached = cached.unwrap_or_default();
            let providers: Vec<Arc<dyn LyricsProvider>> = asked
                .into_iter()
                .filter(|provider| !cached.covers(provider))
                .collect();
            if providers.is_empty() {
                this.update(cx, |this, cx| match this.finished(&id) {
                    true => {
                        log::debug!("lyrics: showing the stored answer");
                        this.show(&id, &cached, &query, cx);
                    }
                    false => this.prepare(&id, &query, cx),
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
            let requested: Vec<&'static str> =
                providers.iter().map(|provider| provider.name()).collect();
            let mut pending = requested.clone();
            let worker = io.spawn(async move { gather(providers, query, sender).await });
            let background = cx.background_executor().clone();
            let mut romanizer = Romanizer::new(ranking.scripts);
            let mut hits = Vec::new();
            let mut ranked = Vec::new();
            let mut instrumental = false;
            let mut displayed: Option<LyricsHit> = None;
            let mut shown: Option<u8> = None;

            while let Some((from, found)) = incoming.recv().await {
                pending.retain(|name| Some(*name) != from);
                // Reshaping a karaoke sheet and romanizing what survives the ranking can take
                // milliseconds, so it never runs on the main thread. The romanizer goes along,
                // so a sheet seen in an earlier ranking is not romanized again.
                let order = ranking.clone();
                (hits, ranked, instrumental, romanizer) = background
                    .spawn(async move {
                        let mut hits = hits;
                        hits.extend(found);
                        let instrumental = music::lyrics::instrumental(&order.query, &hits);
                        let ranked = order.order(hits.clone(), &mut romanizer);
                        (hits, ranked, instrumental, romanizer)
                    })
                    .await;
                let Some(best) = ranked.first().cloned() else {
                    continue;
                };
                let step = depth(&best.lyrics);
                if shown.is_none_or(|shown| step >= shown) {
                    shown = Some(step);
                    displayed = Some(best);
                }
                let waiting = displayed.as_ref().is_some_and(|displayed| {
                    let place = rank_in(&ranking.priority, displayed.source);
                    pending
                        .iter()
                        .any(|name| rank_in(&ranking.priority, name) < place)
                });
                let (painted, anchor) = (ranked.clone(), displayed.clone());
                this.update(cx, |this, cx| {
                    if this.following.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    this.paint(painted, anchor.as_ref(), waiting, ranking.scripts, cx);
                })
                .ok();
            }

            let answered = join(worker).await;

            this.update(cx, |this, cx| {
                let current = this.finished(&id);
                match answered {
                    Ok(answered) => {
                        crate::Network::reached(cx);
                        // Failed requests can leave old sheets in the cache that this ranking
                        // did not see.
                        let reusable = !this.reads_file(&id, cx)
                            && !cached.hits.iter().any(|hit| {
                                enabled.contains(&hit.source)
                                    && requested.contains(&hit.source)
                                    && !answered.contains(&hit.source)
                            });
                        let stamp = this.keep(id.clone(), cached, &hits, answered, cx);
                        match stamp {
                            Some(stamp) if reusable => this.remember(
                                &id,
                                stamp,
                                Arc::new(Shown {
                                    hits: ranked.clone(),
                                    instrumental,
                                    ranking: ranking.as_ref().clone(),
                                }),
                            ),
                            // An answer a source left out of is still ranked for the screen
                            // with everything held, and that source is asked again when it
                            // shows.
                            Some(_) if !this.reads_file(&id, cx) => {
                                this.prepare(&id, &ranking.query, cx);
                            }
                            _ => {}
                        }
                        if current {
                            this.settle(
                                ranked,
                                displayed.as_ref(),
                                instrumental,
                                ranking.scripts,
                                cx,
                            );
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
        romanized: Scripts,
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
        self.catch_up(romanized, cx);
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
    ) -> Option<u64> {
        // A file's own lyrics are read again on every play, so they are never kept.
        if !self.online(&id, cx) {
            return None;
        }
        let fresh: Vec<&'static str> = answered
            .into_iter()
            .filter(|name| *name != LOCAL && !found.answered.contains(name))
            .collect();
        if !fresh.is_empty() {
            found.shown = None;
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
        Some(self.hold(id, found))
    }

    /// Puts up the answer once every source has replied. Unless a word-by-word sheet already
    /// settled the question, this is the best there is and nothing may replace it afterwards.
    fn settle(
        &mut self,
        ranked: Vec<LyricsHit>,
        displayed: Option<&LyricsHit>,
        instrumental: bool,
        romanized: Scripts,
        cx: &mut Context<Self>,
    ) {
        if !self.settled {
            log::debug!("lyrics: settling on the best answer");
            self.settled = true;
            self.pin(ranked, displayed);
            self.state = state_for(&self.hits, instrumental);
            self.catch_up(romanized, cx);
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
        // Preserve any freshly reloaded local hit if an in-flight lookup finished after it.
        if !hits.iter().any(|hit| hit.source == LOCAL) {
            let local_hits: Vec<LyricsHit> = self
                .hits
                .iter()
                .filter(|hit| hit.source == LOCAL)
                .cloned()
                .collect();
            if !local_hits.is_empty() {
                if let Some(query) = self.following_query.as_ref() {
                    hits.extend(local_hits);
                    hits = music::lyrics::rank_with_priority(query, hits, &self.priority);
                    music::lyrics::reshape(&mut hits);
                } else {
                    for hit in local_hits.into_iter().rev() {
                        hits.insert(0, hit);
                    }
                }
            }
        }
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
                    let tokens = code::tokenize_lines(&rewritten.lines, dialect, &backing);
                    if rewritten.complete
                        && let Ok(encoded) = serde_json::to_string(&rewritten.lines)
                    {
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

fn ordered_with_romanizer(
    query: &LyricsQuery,
    hits: Vec<LyricsHit>,
    priority: &[String],
    romanizer: &mut Romanizer,
) -> Vec<LyricsHit> {
    let mut ranked = music::lyrics::rank_with_priority(query, hits, priority);
    music::lyrics::reshape(&mut ranked);
    romanizer.hits(&mut ranked);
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
    /// Given when the answer is held in memory, so a ranking made ahead is only kept with the
    /// answer it was made from.
    stamp: u64,
    /// The answer as last ranked for the screen, made off the main thread, so showing it again
    /// with the same settings costs nothing.
    shown: Option<Arc<Shown>>,
}

impl Found {
    /// Whether `provider` has nothing left to say. A file's own lyrics are never covered, since
    /// they are read again on every play.
    fn covers(&self, provider: &Arc<dyn LyricsProvider>) -> bool {
        provider.name() != LOCAL && self.answered.contains(&provider.name())
    }
}

/// What ranks hits for the screen besides the hits: the track asked about, the sources the
/// listener has on and their order, and the scripts read romanized.
#[derive(Clone, PartialEq)]
struct Ranking {
    query: LyricsQuery,
    enabled: Vec<String>,
    priority: Vec<String>,
    scripts: Scripts,
}

impl Ranking {
    /// Whether `other` ranks the same way for a query that asks the same, so a ranking made
    /// before the decoder corrected the song's length still stands.
    fn ranks_like(&self, other: &Ranking) -> bool {
        self.query.asks_same(&other.query)
            && self.enabled == other.enabled
            && self.priority == other.priority
            && self.scripts == other.scripts
    }

    /// `hits` in the order and shape they are shown in.
    fn order(&self, hits: Vec<LyricsHit>, romanizer: &mut Romanizer) -> Vec<LyricsHit> {
        ordered_with_romanizer(&self.query, hits, &self.priority, romanizer)
    }

    /// What `held` has from the enabled sources, ranked for the screen.
    fn show(&self, held: &[LyricsHit]) -> Shown {
        let hits: Vec<LyricsHit> = held
            .iter()
            .filter(|hit| self.enabled.iter().any(|name| name == hit.source))
            .cloned()
            .collect();
        let instrumental = music::lyrics::instrumental(&self.query, &hits);
        Shown {
            hits: self.order(hits, &mut Romanizer::new(self.scripts)),
            instrumental,
            ranking: self.clone(),
        }
    }
}

/// A held answer ranked for the screen, whether it says the track is instrumental, and what it
/// was ranked with.
struct Shown {
    hits: Vec<LyricsHit>,
    instrumental: bool,
    ranking: Ranking,
}

/// The writing systems the listener reads romanized, none while romanization is off.
fn scripts_of(settings: &AppSettings) -> Scripts {
    match settings.romanized_lyrics() {
        true => {
            let scripts = settings.romanization_scripts();
            WritingSystem::ALL
                .into_iter()
                .filter(|system| scripts.contains(*system))
                .collect()
        }
        false => Scripts::NONE,
    }
}

/// Whether `query` asks what [`query_for`] makes of `track` with the key of `provider` and `id`,
/// compared field by field instead of built and with the length's slack of
/// [`LyricsQuery::fits_length`].
fn asks(query: &LyricsQuery, track: &Track, provider: Option<&'static str>, id: &str) -> bool {
    query.title == track.name
        && *query.artist == *track.artists
        && query.album.as_deref() == (!track.album.is_empty()).then_some(&*track.album)
        && query.fits_length(track.duration)
        && query
            .track
            .as_ref()
            .map(|key| (key.provider, key.id.as_str()))
            == provider.map(|provider| (provider, id))
}

/// Whether a sheet on screen is still the one a romanization was started from: the same lines,
/// or the same text.
fn unchanged(now: &music::Lyrics, then: &music::Lyrics) -> bool {
    match (now, then) {
        (music::Lyrics::Synced { lines: now }, music::Lyrics::Synced { lines: then }) => {
            Arc::ptr_eq(now, then)
        }
        (now @ music::Lyrics::Plain { .. }, then @ music::Lyrics::Plain { .. }) => now == then,
        _ => false,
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
        artist: track.artists.to_string(),
        album: (!track.album.is_empty()).then(|| track.album.to_string()),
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
            attribution: None,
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
