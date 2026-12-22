//! Model scheduler: which models are resident, for how long, and who runs next.
//!
//! - **keep_alive** (per request, else the configured default): an idle
//!   model unloads that long after its last use; `0` = right after the
//!   request, `None` = never.
//! - **Memory fit**: before a load, the estimated footprint must fit in
//!   available RAM minus a reserve; idle models are evicted least-recently-
//!   used first to make room. A load that cannot fit fails instead of
//!   pushing the machine into swap.
//! - **Dictation priority**: models a dictation request touched cannot be
//!   evicted by API requests (only by expiry or another dictation), and
//!   queued dictation inferences run before queued API ones ([`PriorityGate`]).
//!
//! Phase 3 places every model on the CPU (in-process whisper.cpp), so the
//! fit check is RAM-only; VRAM placement arrives with the runners (Phase 4).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use miril_core::MirilError;
use miril_core::capability::Transcribe;
use miril_core::runner::RunnerInfo;
use miril_models::ModelInfo;
use tokio::sync::Notify;

/// Builds a provider from a model file (blocking; runs on the blocking pool).
pub type Loader =
    Arc<dyn Fn(&ModelInfo, &Path) -> Result<Arc<dyn Transcribe>, MirilError> + Send + Sync>;

/// Currently available RAM in MB.
pub type MemProbe = Arc<dyn Fn() -> u64 + Send + Sync>;

/// `None` = keep loaded forever.
pub type KeepAlive = Option<Duration>;

/// Who is asking. Dictation (the desktop hotkey path) outranks API clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Api,
    Dictation,
}

#[derive(Debug)]
pub enum SchedError {
    InsufficientMemory { need_mb: u64, available_mb: u64 },
    Load(MirilError),
}

impl std::fmt::Display for SchedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SchedError::InsufficientMemory {
                need_mb,
                available_mb,
            } => write!(
                f,
                "not enough memory to load model: needs ~{need_mb} MB, {available_mb} MB \
                 available after evicting idle models"
            ),
            SchedError::Load(e) => write!(f, "model load failed: {e}"),
        }
    }
}

/// Parse an Ollama-style keep_alive: seconds ("300", "-1"), or a Go-style
/// duration ("5m", "1h30m", "500ms"). Negative = forever.
pub fn parse_keep_alive(s: &str) -> Result<KeepAlive, String> {
    let s = s.trim();
    let bad = || format!("invalid keep_alive '{s}' (e.g. \"5m\", \"30s\", \"0\", \"-1\")");
    if s.starts_with('-') {
        return Ok(None);
    }
    if let Ok(secs) = s.parse::<f64>() {
        return Ok(Some(Duration::from_secs_f64(secs)));
    }
    let (mut total, mut rest) = (Duration::ZERO, s);
    if rest.is_empty() {
        return Err(bad());
    }
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .ok_or_else(bad)?;
        let n: f64 = rest[..num_end].parse().map_err(|_| bad())?;
        rest = &rest[num_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let secs = match &rest[..unit_end] {
            "ms" => n / 1000.0,
            "s" => n,
            "m" => n * 60.0,
            "h" => n * 3600.0,
            _ => return Err(bad()),
        };
        total += Duration::from_secs_f64(secs);
        rest = &rest[unit_end..];
    }
    Ok(Some(total))
}

/// Rough resident size of a model: file + ~25% runtime buffers + fixed overhead.
fn estimate_mb(info: &ModelInfo) -> u64 {
    info.size_bytes / (1024 * 1024) * 5 / 4 + 64
}

struct Entry {
    info: ModelInfo,
    provider: Arc<dyn Transcribe>,
    ram_mb: u64,
    vram_mb: u64,
    keep_alive: KeepAlive,
    last_used: Instant,
    priority: Priority,
}

impl Entry {
    /// No request holds it (the map's Arc is the only one).
    fn idle(&self) -> bool {
        Arc::strong_count(&self.provider) == 1
    }

    fn expired(&self, now: Instant) -> bool {
        self.keep_alive
            .is_some_and(|ka| now.duration_since(self.last_used) >= ka)
    }
}

/// A loaded model as reported by `/api/ps`.
#[derive(Debug, Clone)]
pub struct Resident {
    pub info: ModelInfo,
    pub mem_mb: u64,
    pub in_use: bool,
    /// `None` = never expires.
    pub expires_at: Option<SystemTime>,
    /// Subprocess runner details, if this model runs in a runner child process.
    pub runner: Option<RunnerInfo>,
}

pub struct Scheduler {
    loaded: Mutex<HashMap<String, Entry>>,
    /// Serializes loads, so two requests never load the same model twice or
    /// race each other's memory accounting.
    load_lock: tokio::sync::Mutex<()>,
    loader: Loader,
    mem_probe: MemProbe,
    reserve_mb: u64,
    default_keep_alive: KeepAlive,
    pub gate: Arc<PriorityGate>,
}

/// Holds a model resident while a request uses it.
pub struct Lease {
    pub provider: Arc<dyn Transcribe>,
    pub loaded_now: bool,
    key: String,
    sched: Arc<Scheduler>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut loaded = self.sched.loaded.lock().unwrap();
        // The entry may since have been replaced (an unhealthy runner is
        // respawned under the same key); only touch the one this lease holds.
        if let Some(e) = loaded
            .get_mut(&self.key)
            .filter(|e| Arc::ptr_eq(&e.provider, &self.provider))
        {
            e.last_used = Instant::now();
            // Entry + this lease = 2: nobody else is using it.
            if e.keep_alive == Some(Duration::ZERO) && Arc::strong_count(&e.provider) == 2 {
                loaded.remove(&self.key);
                tracing::info!(model = %self.key, "unloaded (keep_alive 0)");
            }
        }
    }
}

impl Scheduler {
    pub fn new(
        loader: Loader,
        mem_probe: MemProbe,
        reserve_mb: u64,
        default_keep_alive: KeepAlive,
        parallel: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            loaded: Mutex::new(HashMap::new()),
            load_lock: tokio::sync::Mutex::new(()),
            loader,
            mem_probe,
            reserve_mb,
            default_keep_alive,
            gate: PriorityGate::new(parallel.max(1)),
        })
    }

    fn lease_existing(
        self: &Arc<Self>,
        key: &str,
        keep_alive: Option<KeepAlive>,
        prio: Priority,
    ) -> Option<Lease> {
        let mut loaded = self.loaded.lock().unwrap();
        if loaded.get(key).is_some_and(|e| !e.provider.healthy()) {
            loaded.remove(key);
            tracing::warn!(model = %key, "evicted unhealthy runner; will respawn");
            return None;
        }
        let e = loaded.get_mut(key)?;
        if let Some(ka) = keep_alive {
            e.keep_alive = ka;
        }
        e.priority = e.priority.max(prio);
        e.last_used = Instant::now();
        Some(Lease {
            provider: e.provider.clone(),
            loaded_now: false,
            key: key.to_string(),
            sched: self.clone(),
        })
    }

    /// Get `info` resident (loading it from `path` if needed) and lease it.
    /// `keep_alive: None` = keep the current / default setting.
    pub async fn acquire(
        self: &Arc<Self>,
        info: &ModelInfo,
        path: PathBuf,
        keep_alive: Option<KeepAlive>,
        prio: Priority,
    ) -> Result<Lease, SchedError> {
        let key = info.reference.as_str();
        if let Some(l) = self.lease_existing(key, keep_alive, prio) {
            return Ok(l);
        }

        // Run the cold load inside a detached task that owns `load_lock` for
        // the full load. If the caller drops `acquire` mid-load, the load
        // finishes and leaves the model resident (idle, default keep_alive) so
        // a concurrent or follow-up acquire cannot start a second load against
        // the same free-RAM reading.
        let sched = self.clone();
        let info = info.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let key = info.reference.as_str();
            let _loading = sched.load_lock.lock().await;
            if tx.is_closed() {
                return;
            }
            if let Some(l) = sched.lease_existing(key, keep_alive, prio) {
                let _ = tx.send(Ok(l));
                return;
            }

            let need_mb = estimate_mb(&info);
            if let Err(e) = sched.make_room(need_mb, prio) {
                let _ = tx.send(Err(e));
                return;
            }

            // ponytail: no crash-loop backoff. If a model crashes on load
            // repeatedly, each request pays a failed load; add backoff if that
            // shows up in practice.
            let (loader, info2) = (sched.loader.clone(), info.clone());
            let started = Instant::now();
            let provider = match tokio::task::spawn_blocking(move || loader(&info2, &path)).await {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => {
                    let _ = tx.send(Err(SchedError::Load(e)));
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Err(SchedError::Load(MirilError::Model(format!(
                        "load task failed: {e}"
                    )))));
                    return;
                }
            };

            // ponytail: RSS undercounts mmapped weights that are not touched yet;
            // keep the manifest estimate as a floor on RAM.
            let (rss_mb, vram_mb) = provider
                .runner_info()
                .map_or((0, 0), |r| (r.rss_mb, r.vram_mb));
            let ram_mb = need_mb.max(rss_mb);
            tracing::info!(
                model = %key,
                ms = started.elapsed().as_millis() as u64,
                need_mb,
                ram_mb,
                vram_mb,
                "loaded"
            );

            let caller_alive = !tx.is_closed();
            let entry_keep_alive = if caller_alive {
                keep_alive.unwrap_or(sched.default_keep_alive)
            } else {
                sched.default_keep_alive
            };

            let dropped_lease = {
                let mut loaded = sched.loaded.lock().unwrap();
                loaded.insert(
                    key.to_string(),
                    Entry {
                        info: info.clone(),
                        provider: provider.clone(),
                        ram_mb,
                        vram_mb,
                        keep_alive: entry_keep_alive,
                        last_used: Instant::now(),
                        priority: prio,
                    },
                );

                if !caller_alive {
                    return;
                }

                let lease = Lease {
                    provider,
                    loaded_now: true,
                    key: key.to_string(),
                    sched: sched.clone(),
                };
                // Publish the lease and restore the default on failed delivery
                // before another caller can change this entry's keep_alive.
                match tx.send(Ok(lease)) {
                    Err(Ok(lease)) => {
                        loaded.get_mut(key).unwrap().keep_alive = sched.default_keep_alive;
                        Some(lease)
                    }
                    _ => None,
                }
            };
            // Lease::drop locks loaded too, so drop only after releasing it.
            drop(dropped_lease);
        });

        match rx.await {
            Ok(res) => res,
            Err(_) => Err(SchedError::Load(MirilError::Model(
                "load task terminated unexpectedly".into(),
            ))),
        }
    }

    /// Evict idle models (LRU, never ones a higher-priority caller pinned)
    /// until `need_mb` fits; evicts nothing if even that would not suffice.
    fn make_room(&self, need_mb: u64, prio: Priority) -> Result<(), SchedError> {
        let mut loaded = self.loaded.lock().unwrap();
        let mut budget = (self.mem_probe)().saturating_sub(self.reserve_mb);
        if need_mb <= budget {
            return Ok(());
        }
        let mut victims: Vec<(&String, &Entry)> = loaded
            .iter()
            .filter(|(_, e)| e.idle() && e.priority <= prio)
            .collect();
        victims.sort_by_key(|(_, e)| e.last_used);
        let mut chosen = Vec::new();
        for (k, e) in victims {
            if budget >= need_mb {
                break;
            }
            budget += e.ram_mb;
            chosen.push(k.clone());
        }
        if budget < need_mb {
            return Err(SchedError::InsufficientMemory {
                need_mb,
                available_mb: budget,
            });
        }
        for k in chosen {
            loaded.remove(&k);
            tracing::info!(model = %k, "evicted (LRU) to fit a new model");
        }
        Ok(())
    }

    /// Unload expired or unhealthy idle models; returns how many.
    pub fn reap(&self) -> usize {
        let now = Instant::now();
        let mut loaded = self.loaded.lock().unwrap();
        let before = loaded.len();
        loaded.retain(|k, e| {
            let dead = e.idle() && !e.provider.healthy();
            let expired = e.idle() && e.expired(now);
            if dead {
                tracing::warn!(model = %k, "unloaded (unhealthy runner)");
            } else if expired {
                tracing::info!(model = %k, "unloaded (keep_alive expired)");
            }
            !(dead || expired)
        });
        before - loaded.len()
    }

    /// Drop a model from memory (requests already holding it finish first).
    pub fn unload(&self, reference: &str) -> bool {
        self.loaded.lock().unwrap().remove(reference).is_some()
    }

    pub fn resident(&self) -> Vec<Resident> {
        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut out: Vec<Resident> = self
            .loaded
            .lock()
            .unwrap()
            .values()
            .map(|e| Resident {
                info: e.info.clone(),
                mem_mb: e.ram_mb.saturating_add(e.vram_mb),
                in_use: !e.idle(),
                expires_at: e
                    .keep_alive
                    .map(|ka| wall + (e.last_used + ka).saturating_duration_since(now)),
                runner: e.provider.runner_info(),
            })
            .collect();
        out.sort_by(|a, b| a.info.reference.cmp(&b.info.reference));
        out
    }
}

/// Bounds concurrent local inference; waiting dictation requests are served
/// before waiting API requests. Running inferences are never interrupted.
pub struct PriorityGate {
    state: Mutex<GateState>,
    notify: Notify,
}

struct GateState {
    free: usize,
    dictation_waiting: usize,
}

/// One inference slot; released on drop.
pub struct GatePermit(Arc<PriorityGate>);

impl Drop for GatePermit {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().free += 1;
        self.0.notify.notify_waiters();
    }
}

/// Unregisters a cancelled dictation waiter so API requests don't starve.
struct DictationWaiter<'a>(&'a PriorityGate, bool);

impl Drop for DictationWaiter<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.state.lock().unwrap().dictation_waiting -= 1;
            self.0.notify.notify_waiters();
        }
    }
}

impl PriorityGate {
    pub fn new(slots: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState {
                free: slots,
                dictation_waiting: 0,
            }),
            notify: Notify::new(),
        })
    }

    pub async fn acquire(self: &Arc<Self>, prio: Priority) -> GatePermit {
        let mut waiter = DictationWaiter(self, false);
        loop {
            // Register for wake-ups before checking, so a release between the
            // check and the await is not missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut s = self.state.lock().unwrap();
                if s.free > 0 && (prio == Priority::Dictation || s.dictation_waiting == 0) {
                    s.free -= 1;
                    if waiter.1 {
                        s.dictation_waiting -= 1;
                        waiter.1 = false;
                    }
                    return GatePermit(self.clone());
                }
                if prio == Priority::Dictation && !waiter.1 {
                    s.dictation_waiting += 1;
                    waiter.1 = true;
                }
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miril_core::capability::{
        BoxFuture, Capability, CostHint, Provider, ProviderDescriptor, TranscribeSession,
    };
    use miril_core::{AudioBuffer, Transcription};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Takes `mb` of the fake free-memory pool while alive.
    struct Fake {
        d: ProviderDescriptor,
        mb: u64,
        free: Arc<AtomicU64>,
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            self.free.fetch_add(self.mb, Ordering::SeqCst);
        }
    }
    impl Provider for Fake {
        fn descriptor(&self) -> &ProviderDescriptor {
            &self.d
        }
    }
    impl Transcribe for Fake {
        fn transcribe(
            &self,
            _: AudioBuffer,
            _: Option<String>,
        ) -> BoxFuture<'_, Result<Transcription, MirilError>> {
            unimplemented!()
        }
        fn start_session(&self) -> TranscribeSession {
            unimplemented!()
        }
    }

    fn model(name: &str, mb: u64) -> ModelInfo {
        // estimate_mb = size_mb * 5/4 + 64: pick size so the estimate is `mb`.
        let mut m = miril_models::ModelRegistry::with_default_models()
            .resolve("whisper:tiny")
            .unwrap()
            .clone();
        m.reference = format!("{name}:t");
        m.size_bytes = (mb - 64) * 4 / 5 * 1024 * 1024;
        assert_eq!(estimate_mb(&m), mb);
        m
    }

    /// Scheduler over a fake 1000 MB pool, no reserve.
    fn sched(keep_alive: KeepAlive) -> (Arc<Scheduler>, Arc<AtomicU64>) {
        let free = Arc::new(AtomicU64::new(1000));
        let pool = free.clone();
        let loader: Loader = Arc::new(move |info, _| {
            let mb = estimate_mb(info);
            pool.fetch_sub(mb, Ordering::SeqCst);
            Ok(Arc::new(Fake {
                d: ProviderDescriptor {
                    id: info.reference.clone(),
                    capabilities: vec![Capability::Transcribe],
                    streaming: false,
                    local: true,
                    cost_hint: CostHint::Free,
                },
                mb,
                free: pool.clone(),
            }))
        });
        let probe_pool = free.clone();
        let probe: MemProbe = Arc::new(move || probe_pool.load(Ordering::SeqCst));
        (Scheduler::new(loader, probe, 0, keep_alive, 1), free)
    }

    fn names(s: &Scheduler) -> Vec<String> {
        s.resident().into_iter().map(|r| r.info.reference).collect()
    }

    async fn use_once(s: &Arc<Scheduler>, m: &ModelInfo, p: Priority) -> Result<(), SchedError> {
        s.acquire(m, PathBuf::new(), None, p).await.map(drop)
    }

    #[tokio::test]
    async fn lru_eviction_keeps_recently_used() {
        let (s, _) = sched(None);
        let (a, b, c) = (model("a", 404), model("b", 404), model("c", 404));
        use_once(&s, &a, Priority::Api).await.unwrap();
        use_once(&s, &b, Priority::Api).await.unwrap();
        use_once(&s, &a, Priority::Api).await.unwrap(); // a is now most recent
        use_once(&s, &c, Priority::Api).await.unwrap(); // must evict b
        assert_eq!(names(&s), ["a:t", "c:t"]);
    }

    #[tokio::test]
    async fn in_use_models_are_never_evicted() {
        let (s, _) = sched(None);
        let (a, b, c) = (model("a", 404), model("b", 404), model("c", 404));
        let _la = s
            .acquire(&a, PathBuf::new(), None, Priority::Api)
            .await
            .unwrap();
        let _lb = s
            .acquire(&b, PathBuf::new(), None, Priority::Api)
            .await
            .unwrap();
        let err = use_once(&s, &c, Priority::Dictation).await.unwrap_err();
        assert!(matches!(
            err,
            SchedError::InsufficientMemory {
                need_mb: 404,
                available_mb: 192
            }
        ));
        assert_eq!(names(&s), ["a:t", "b:t"]); // nothing evicted on failure
    }

    #[tokio::test]
    async fn api_cannot_evict_dictation_models() {
        let (s, _) = sched(None);
        let (a, b) = (model("a", 604), model("b", 604));
        use_once(&s, &a, Priority::Dictation).await.unwrap();
        assert!(use_once(&s, &b, Priority::Api).await.is_err());
        assert_eq!(names(&s), ["a:t"]);
        use_once(&s, &b, Priority::Dictation).await.unwrap();
        assert_eq!(names(&s), ["b:t"]);
    }

    #[tokio::test]
    async fn keep_alive_zero_and_expiry() {
        let (s, free) = sched(Some(Duration::from_secs(3600)));
        let a = model("a", 104);
        s.acquire(
            &a,
            PathBuf::new(),
            Some(Some(Duration::ZERO)),
            Priority::Api,
        )
        .await
        .map(drop)
        .unwrap();
        assert!(names(&s).is_empty());
        assert_eq!(free.load(Ordering::SeqCst), 1000); // memory returned

        let lease = s
            .acquire(
                &a,
                PathBuf::new(),
                Some(Some(Duration::from_millis(1))),
                Priority::Api,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(s.reap(), 0, "in-use model must not expire");
        drop(lease);
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(s.reap(), 1);

        use_once(&s, &a, Priority::Api).await.unwrap(); // default 1h
        assert_eq!(s.reap(), 0);
        assert!(s.resident()[0].expires_at.is_some());
        assert!(s.unload("a:t"));
    }

    #[test]
    fn keep_alive_parsing() {
        let d = |s| parse_keep_alive(s).unwrap();
        assert_eq!(d("5m"), Some(Duration::from_secs(300)));
        assert_eq!(d("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(d("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(d("30"), Some(Duration::from_secs(30)));
        assert_eq!(d("0"), Some(Duration::ZERO));
        assert_eq!(d("-1"), None);
        assert_eq!(d("-1m"), None);
        for bad in ["", "5x", "m", "1.2.3s"] {
            assert!(parse_keep_alive(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn gate_serves_waiting_dictation_before_api() {
        let gate = PriorityGate::new(1);
        let held = gate.acquire(Priority::Api).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for (prio, name) in [(Priority::Api, "api"), (Priority::Dictation, "dictation")] {
            let (g, tx) = (gate.clone(), tx.clone());
            tokio::spawn(async move {
                let _p = g.acquire(prio).await;
                tx.send(name).unwrap();
            });
            tokio::time::sleep(Duration::from_millis(10)).await; // api queues first
        }
        drop(held);
        assert_eq!(rx.recv().await, Some("dictation"));
        assert_eq!(rx.recv().await, Some("api"));
    }

    #[tokio::test]
    async fn cancelled_dictation_waiter_does_not_block_api() {
        let gate = PriorityGate::new(1);
        let held = gate.acquire(Priority::Api).await;
        let g = gate.clone();
        let dictation = tokio::spawn(async move { drop(g.acquire(Priority::Dictation).await) });
        tokio::time::sleep(Duration::from_millis(10)).await;
        dictation.abort();
        let _ = dictation.await;
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), gate.acquire(Priority::Api))
            .await
            .expect("api starved by a cancelled dictation waiter");
    }

    struct RunnerFake {
        d: ProviderDescriptor,
        healthy: Arc<std::sync::atomic::AtomicBool>,
        info: RunnerInfo,
    }
    impl Provider for RunnerFake {
        fn descriptor(&self) -> &ProviderDescriptor {
            &self.d
        }
        fn healthy(&self) -> bool {
            self.healthy.load(Ordering::SeqCst)
        }
        fn runner_info(&self) -> Option<RunnerInfo> {
            Some(self.info.clone())
        }
    }
    impl Transcribe for RunnerFake {
        fn transcribe(
            &self,
            _: AudioBuffer,
            _: Option<String>,
        ) -> BoxFuture<'_, Result<Transcription, MirilError>> {
            unimplemented!()
        }
        fn start_session(&self) -> TranscribeSession {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn unhealthy_provider_is_replaced_on_next_acquire() {
        use std::sync::atomic::{AtomicBool, AtomicU32};

        let next_pid = Arc::new(AtomicU32::new(100));
        let health_flags: Arc<Mutex<Vec<Arc<AtomicBool>>>> = Arc::new(Mutex::new(Vec::new()));
        let pid_ctr = next_pid.clone();
        let flags = health_flags.clone();
        let loader: Loader = Arc::new(move |info, _| {
            let pid = pid_ctr.fetch_add(1, Ordering::SeqCst);
            let h = Arc::new(AtomicBool::new(true));
            flags.lock().unwrap().push(h.clone());
            Ok(Arc::new(RunnerFake {
                d: ProviderDescriptor {
                    id: info.reference.clone(),
                    capabilities: vec![Capability::Transcribe],
                    streaming: false,
                    local: true,
                    cost_hint: CostHint::Free,
                },
                healthy: h,
                info: RunnerInfo {
                    pid,
                    backend: "cpu".into(),
                    device: "test-cpu".into(),
                    threads: 4,
                    rss_mb: 256,
                    vram_mb: 0,
                },
            }))
        });
        let s = Scheduler::new(loader, Arc::new(|| 4096), 0, None, 1);
        let m = model("parakeet", 204);

        let l1 = s
            .acquire(&m, PathBuf::new(), None, Priority::Api)
            .await
            .unwrap();
        assert!(l1.loaded_now);
        assert_eq!(l1.provider.runner_info().unwrap().pid, 100);
        drop(l1);

        // Resident and healthy -> reused without reload.
        let l2 = s
            .acquire(&m, PathBuf::new(), None, Priority::Api)
            .await
            .unwrap();
        assert!(!l2.loaded_now);
        assert_eq!(l2.provider.runner_info().unwrap().pid, 100);
        drop(l2);

        // Mark first runner dead -> next acquire evicts it and spawns a fresh one.
        health_flags.lock().unwrap()[0].store(false, Ordering::SeqCst);
        let l3 = s
            .acquire(&m, PathBuf::new(), None, Priority::Api)
            .await
            .unwrap();
        assert!(l3.loaded_now);
        assert_eq!(l3.provider.runner_info().unwrap().pid, 101);
        assert_eq!(s.resident()[0].runner.as_ref().unwrap().pid, 101);
        drop(l3);

        // Background reap also removes an idle unhealthy runner.
        health_flags.lock().unwrap()[1].store(false, Ordering::SeqCst);
        assert_eq!(s.reap(), 1);
        assert!(s.resident().is_empty());
    }

    #[tokio::test]
    async fn measured_memory_updates_resident_with_estimate_floor() {
        use std::sync::atomic::AtomicBool;

        let loader: Loader = Arc::new(|info, _| {
            let (rss_mb, vram_mb) = if info.reference.starts_with("big:") {
                (600, 400) // 1000 MB > 204 MB estimate
            } else {
                (50, 0) // 50 MB < 404 MB estimate (floor applies)
            };
            Ok(Arc::new(RunnerFake {
                d: ProviderDescriptor {
                    id: info.reference.clone(),
                    capabilities: vec![Capability::Transcribe],
                    streaming: false,
                    local: true,
                    cost_hint: CostHint::Free,
                },
                healthy: Arc::new(AtomicBool::new(true)),
                info: RunnerInfo {
                    pid: 42,
                    backend: "vulkan".into(),
                    device: "test-gpu".into(),
                    threads: 8,
                    rss_mb,
                    vram_mb,
                },
            }))
        });
        let s = Scheduler::new(loader, Arc::new(|| 8192), 0, None, 1);

        let big = model("big", 204);
        use_once(&s, &big, Priority::Api).await.unwrap();
        let small = model("small", 404);
        use_once(&s, &small, Priority::Api).await.unwrap();

        let res = s.resident();
        let big_r = res.iter().find(|r| r.info.reference == "big:t").unwrap();
        assert_eq!(big_r.mem_mb, 1000);
        assert_eq!(big_r.runner.as_ref().unwrap().vram_mb, 400);

        let small_r = res.iter().find(|r| r.info.reference == "small:t").unwrap();
        assert_eq!(small_r.mem_mb, 404); // estimate stays as floor
    }

    #[tokio::test]
    async fn eviction_credits_only_ram_not_vram() {
        use std::sync::atomic::AtomicBool;

        let loader: Loader = Arc::new(|info, _| {
            Ok(Arc::new(RunnerFake {
                d: ProviderDescriptor {
                    id: info.reference.clone(),
                    capabilities: vec![Capability::Transcribe],
                    streaming: false,
                    local: true,
                    cost_hint: CostHint::Free,
                },
                healthy: Arc::new(AtomicBool::new(true)),
                info: RunnerInfo {
                    pid: 77,
                    backend: "vulkan".into(),
                    device: "test-gpu".into(),
                    threads: 4,
                    rss_mb: 300,
                    vram_mb: 800,
                },
            }))
        });

        // Case 1: estimate (204) < rss (300) => ram_mb = 300, vram_mb = 800.
        let free = Arc::new(AtomicU64::new(1000));
        let probe_free = free.clone();
        let s = Scheduler::new(
            loader.clone(),
            Arc::new(move || probe_free.load(Ordering::SeqCst)),
            0,
            None,
            1,
        );
        let gpu_small = model("gpu-small", 204);
        use_once(&s, &gpu_small, Priority::Api).await.unwrap();
        let r = &s.resident()[0];
        assert_eq!(r.mem_mb, 1100); // RAM (300) + VRAM (800) for /api/ps size
        assert_eq!(r.runner.as_ref().unwrap().vram_mb, 800);

        free.store(500, Ordering::SeqCst);
        let err = use_once(&s, &model("too-big", 804), Priority::Api)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                SchedError::InsufficientMemory {
                    need_mb: 804,
                    available_mb: 800,
                }
            ),
            "expected available_mb = 500 + 300 = 800 (excluding 800 MB VRAM), got {err:?}"
        );
        assert_eq!(names(&s), ["gpu-small:t"]);

        use_once(&s, &model("fits", 799), Priority::Api)
            .await
            .unwrap();
        assert_eq!(names(&s), ["fits:t"]);

        // Case 2: estimate (404) > rss (300) => ram_mb = max(404, 300) = 404.
        let free2 = Arc::new(AtomicU64::new(1000));
        let probe_free2 = free2.clone();
        let s2 = Scheduler::new(
            loader,
            Arc::new(move || probe_free2.load(Ordering::SeqCst)),
            0,
            None,
            1,
        );
        let gpu_large = model("gpu-large", 404);
        use_once(&s2, &gpu_large, Priority::Api).await.unwrap();
        assert_eq!(s2.resident()[0].mem_mb, 1204); // RAM (404) + VRAM (800)

        free2.store(500, Ordering::SeqCst);
        let err = use_once(&s2, &model("too-big2", 909), Priority::Api)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                SchedError::InsufficientMemory {
                    need_mb: 909,
                    available_mb: 904,
                }
            ),
            "expected available_mb = 500 + 404 = 904, got {err:?}"
        );
        use_once(&s2, &model("fits2", 904), Priority::Api)
            .await
            .unwrap();
        assert_eq!(names(&s2), ["fits2:t"]);
    }

    #[tokio::test]
    async fn cancelled_cold_load_finishes_and_is_reused_by_next_acquire() {
        use std::sync::Weak;
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let created: Arc<Mutex<Vec<Weak<dyn Transcribe>>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_l = calls.clone();
        let created_l = created.clone();
        let free = Arc::new(AtomicU64::new(2048));
        let pool = free.clone();

        let loader: Loader = Arc::new(move |info, _| {
            calls_l.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            let p: Arc<dyn Transcribe> = Arc::new(Fake {
                d: ProviderDescriptor {
                    id: info.reference.clone(),
                    capabilities: vec![Capability::Transcribe],
                    streaming: false,
                    local: true,
                    cost_hint: CostHint::Free,
                },
                mb: estimate_mb(info),
                free: pool.clone(),
            });
            created_l.lock().unwrap().push(Arc::downgrade(&p));
            Ok(p)
        });

        let default_ka = Some(Duration::from_secs(300));
        let s = Scheduler::new(loader, Arc::new(|| 2048), 0, default_ka, 1);
        let m = model("slow", 204);

        let dropped = tokio::time::timeout(
            Duration::from_millis(50),
            s.acquire(
                &m,
                PathBuf::new(),
                Some(Some(Duration::ZERO)),
                Priority::Api,
            ),
        )
        .await;
        assert!(
            dropped.is_err(),
            "first acquire should have timed out mid-load"
        );

        let lease = s
            .acquire(&m, PathBuf::new(), None, Priority::Api)
            .await
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "loader must run exactly once despite cancelled first acquire"
        );
        assert!(!lease.loaded_now);
        let first_weak = created.lock().unwrap()[0].clone();
        assert!(
            Weak::ptr_eq(&Arc::downgrade(&lease.provider), &first_weak),
            "second lease must reuse the exact provider loaded by the first task"
        );

        drop(lease);
        let res = s.resident();
        assert_eq!(res.len(), 1);
        assert!(!res[0].in_use);
        assert!(res[0].expires_at.is_some());
    }
}
