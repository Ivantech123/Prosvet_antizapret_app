//! Мозг приложения: включение, автоподбор стратегии, сторож.

mod network;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::aidns::AiDns;
use crate::appupdate::{self, AppUpdate};
use crate::engine::{Engine, Log};
use crate::paths::{Paths, IPSET_NONE};
use crate::schedule;
use crate::settings::{self, IpsetMode, Score, Settings, State};
use crate::strategy::{self, EngineKind, Strategy};
use crate::system::{self, Conflict};
use crate::tester::{self, Report, ServiceStatus};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Starting,
    On,
    Testing,
    Updating,
    Error,
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyRef {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Progress {
    pub done: u32,
    pub total: u32,
    pub name: String,
    pub best: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub mode: Mode,
    pub network: network::NetworkInfo,
    pub strategy: Option<StrategyRef>,
    pub services: Vec<ServiceStatus>,
    pub message: Option<String>,
    pub progress: Option<Progress>,
    pub checked_at: Option<u64>,
    pub conflicts: Vec<Conflict>,
    /// ИИ-сервисы: None — функция выключена, Some(ok) — результат проверки.
    pub ai: Option<AiState>,
    pub ai_history: Vec<crate::aidns::Sample>,
    /// Доступна новая версия Prosvet.
    pub app_update: Option<AppUpdate>,
    /// Приложение только что обновилось до этой версии (показать «что нового»).
    pub updated_to: Option<String>,
    /// Обход на паузе до этого момента (unix-время), потом включится сам.
    pub paused_until: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AiState {
    /// checking | ok | blocked | error
    pub state: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyInfo {
    #[serde(flatten)]
    pub strategy: Strategy,
    pub score: Option<Score>,
    pub active: bool,
}

pub struct Controller {
    pub app: AppHandle,
    pub paths: Paths,
    pub log: Log,
    settings: Mutex<Settings>,
    network: Mutex<network::Book>,
    configuration: tokio::sync::Mutex<()>,
    exiting: AtomicBool,
    state: Mutex<State>,
    engine: Mutex<Engine>,
    status: Mutex<Status>,
    op: tokio::sync::Mutex<()>,
    cancel: AtomicBool,
    /// Пользователь выключил обход, пока шла операция, — не включаться по её итогам.
    disabled: AtomicBool,
    /// Идёт загрузка и установка новой версии.
    installing: AtomicBool,
    /// Поколение паузы: новая пауза или ручное включение отменяют старый таймер.
    pause_gen: AtomicU32,
    watchdog_fails: AtomicU32,
    ai: AiDns,
    ai_lock: tokio::sync::Mutex<()>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn score_of(r: &Report) -> Score {
    Score { passed: r.passed, total: r.total, latency_ms: r.latency_ms, at: now() }
}

/// Лучше ли `a`, чем `b`: больше пройденных проверок, при равенстве — быстрее.
fn better(a: &Score, b: &Score) -> bool {
    a.passed > b.passed || (a.passed == b.passed && a.latency_ms < b.latency_ms)
}

impl Controller {
    pub fn new(app: AppHandle, paths: Paths) -> Arc<Self> {
        let emitter = app.clone();
        let _ = std::fs::create_dir_all(&paths.data);
        let log = Log::new(Some(&paths.data.join("prosvet.log")), move |line| {
            let _ = emitter.emit("log", line);
        });
        let mut settings: Settings = settings::load(&paths.settings);
        let state: State = settings::load(&paths.state);
        // Остатки прошлого самообновления: установщик уже отработал.
        let _ = fs::remove_dir_all(&paths.update);
        let version = env!("CARGO_PKG_VERSION");
        let updated_to = (!settings.last_version.is_empty() && settings.last_version != version).then(|| version.to_string());
        if settings.last_version != version {
            settings.last_version = version.to_string();
            settings::save(&paths.settings, &settings);
        }
        if let Some(v) = &updated_to {
            log.push(format!("Prosvet обновлён до {v}"));
        }
        let network = network::Book::load(&paths, &mut settings);
        let info = network.info(0);
        let controller = Arc::new(Self {
            network: Mutex::new(network),
            configuration: tokio::sync::Mutex::new(()),
            exiting: AtomicBool::new(false),
            app,
            log,
            settings: Mutex::new(settings),
            state: Mutex::new(state),
            engine: Mutex::new(Engine::new()),
            status: Mutex::new(Status { network: info, updated_to, ..Status::default() }),
            op: tokio::sync::Mutex::new(()),
            cancel: AtomicBool::new(false),
            disabled: AtomicBool::new(false),
            installing: AtomicBool::new(false),
            pause_gen: AtomicU32::new(0),
            watchdog_fails: AtomicU32::new(0),
            ai: AiDns::new(),
            ai_lock: tokio::sync::Mutex::new(()),
            paths,
        });
        if controller.status().network.count > 0 {
            if let Err(e) = controller.write_ipset(controller.settings().ipset) { controller.log.push(format!("Профиль IP: {e}")); }
        }
        controller
    }

    // ------------------------------------------------------------ состояние

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn update(&self, f: impl FnOnce(&mut Status)) {
        let snapshot = {
            let mut s = self.status.lock().unwrap();
            f(&mut s);
            s.clone()
        };
        crate::tray::refresh(&self.app, &snapshot);
        let _ = self.app.emit("status", &snapshot);
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    fn save_settings(&self) {
        let settings = self.settings.lock().unwrap();
        let mut book = self.network.lock().unwrap();
        if let Err(e) = book.persist_active(&settings, &self.paths) {
            self.log.push(format!("Не удалось сохранить профиль: {e}"));
        }
        let global = book.global(&settings);
        settings::save(&self.paths.settings, &global);
    }

    fn remember(&self, id: &str, r: &Report) {
        let mut st = self.state.lock().unwrap();
        st.scores.insert(id.to_string(), score_of(r));
        settings::save(&self.paths.state, &*st);
    }

    pub fn strategies(&self) -> Vec<StrategyInfo> {
        let st = self.state.lock().unwrap();
        let active = self.engine.lock().unwrap().current.clone();
        strategy::load_all(&self.paths)
            .into_iter()
            .map(|s| StrategyInfo {
                score: st.scores.get(&s.id).cloned(),
                active: active.as_deref() == Some(s.id.as_str()),
                strategy: s,
            })
            .collect()
    }

    fn find(&self, id: &str) -> Option<Strategy> {
        strategy::load_all(&self.paths).into_iter().find(|s| s.id == id)
    }

    /// Порядок перебора: последняя рабочая, затем ранее успешные, затем остальные.
    fn candidates(&self) -> Vec<Strategy> {
        let set = self.settings();
        let st = self.state.lock().unwrap().clone();
        let mut all = strategy::load_all(&self.paths);
        // Игровой фильтр есть только в стратегиях Flowseal.
        if set.game_filter != settings::GameFilter::Off {
            all.sort_by_key(|s| s.engine != EngineKind::Z1);
        }
        let mut out = Vec::new();
        if let Some(id) = &set.strategy {
            if let Some(i) = all.iter().position(|s| &s.id == id) {
                out.push(all.remove(i));
            }
        }
        let (mut good, rest): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|s| st.scores.get(&s.id).is_some_and(|sc| sc.total > 0 && sc.passed == sc.total));
        good.sort_by(|a, b| {
            let (sa, sb) = (&st.scores[&a.id], &st.scores[&b.id]);
            sa.latency_ms.cmp(&sb.latency_ms)
        });
        out.extend(good);
        out.extend(rest);
        out
    }

    // ------------------------------------------------------------ движок

    fn exe(&self, kind: EngineKind) -> std::path::PathBuf {
        match kind {
            EngineKind::Z1 => self.paths.z1_exe(),
            EngineKind::Z2 => self.paths.z2_exe(),
        }
    }

    fn launch(&self, s: &Strategy) -> Result<()> {
        // Сначала гасим свой движок, иначе он сам попадёт в «конфликты».
        self.stop_engine();
        let conflicts = system::conflicts(None);
        if !conflicts.is_empty() {
            let names = conflicts.iter().map(|c| c.title.clone()).collect::<Vec<_>>().join(", ");
            self.update(|st| st.conflicts = conflicts);
            bail!("уже работает другой обход: {names}");
        }
        let args = s.expand(&self.paths, self.settings().game_filter);
        let mut engine = self.engine.lock().unwrap();
        if self.disabled.load(Ordering::SeqCst) { bail!("Обход выключен"); }
        engine.start(&s.id, &self.exe(s.engine), &args, &self.log)?;
        Ok(())
    }

    /// Запуск с проверкой, что процесс не упал сразу (ошибка аргументов, драйвер).
    async fn launch_checked(&self, s: &Strategy) -> Result<()> {
        self.launch(s)?;
        tokio::time::sleep(Duration::from_millis(1300)).await;
        if !self.engine.lock().unwrap().alive() {
            let tail = self.log.tail(3).join(" | ");
            bail!("движок завершился: {tail}");
        }
        Ok(())
    }

    fn stop_engine(&self) {
        self.engine.lock().unwrap().stop();
    }

    // ------------------------------------------------------------ команды

    /// Главная кнопка. Пробует сохранённую стратегию, при неудаче — подбирает новую.
    pub async fn enable(self: &Arc<Self>) -> Result<()> {
        self.disabled.store(false, Ordering::SeqCst);
        self.clear_pause();
        let _g = self.op.lock().await;
        system::ensure_tcp_timestamps();
        let saved = self.settings().strategy.and_then(|id| self.find(&id));
        let Some(s) = saved else {
            return self.auto_select_locked().await;
        };
        self.update(|st| {
            st.mode = Mode::Starting;
            st.message = Some("Запуск…".into());
            st.strategy = Some(StrategyRef { id: s.id.clone(), name: s.name.clone() });
        });
        if let Err(e) = self.launch_checked(&s).await {
            self.fail(e);
            return Ok(());
        }
        let r = tester::run().await;
        let prev = self.state.lock().unwrap().scores.get(&s.id).cloned();
        let ok = r.all_ok() || prev.is_some_and(|p| r.passed >= p.passed);
        if ok {
            self.remember(&s.id, &r);
            self.set_on(&s, &r, None);
            Ok(())
        } else {
            self.log.push(format!("Стратегия «{}» больше не справляется ({}/{}), подбираю новую", s.name, r.passed, r.total));
            self.auto_select_locked().await
        }
    }

    pub fn disable(&self) {
        self.clear_pause();
        self.disabled.store(true, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        self.stop_engine();
        self.log.push("■ обход выключен");
        self.update(|st| {
            st.mode = Mode::Off;
            st.message = None;
            st.progress = None;
        });
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Выключает обход на `minutes` минут; потом он включится сам.
    pub fn pause(self: &Arc<Self>, minutes: u64) {
        self.disable();
        let until = now() + minutes * 60;
        let gen = self.pause_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.log.push(format!("Пауза на {minutes} мин"));
        self.update(|st| st.paused_until = Some(until));
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            // Сверяемся с часами, а не спим одним куском: компьютер мог уснуть.
            while now() < until {
                tokio::time::sleep(Duration::from_secs(15)).await;
                if me.pause_gen.load(Ordering::SeqCst) != gen {
                    return;
                }
            }
            if me.pause_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            me.log.push("Пауза закончилась");
            let _ = me.enable().await;
            me.notify("Пауза закончилась", "Обход снова включён");
        });
    }

    fn clear_pause(&self) {
        self.pause_gen.fetch_add(1, Ordering::SeqCst);
        if self.status().paused_until.is_some() {
            self.update(|st| st.paused_until = None);
        }
    }

    /// Уведомление Windows — только если окно не в фокусе (иначе и так всё видно).
    fn notify(&self, title: &str, body: &str) {
        if !self.settings().notifications {
            return;
        }
        let focused = self.app.get_webview_window("main").is_some_and(|w| w.is_focused().unwrap_or(false));
        if focused {
            return;
        }
        let _ = self.app.notification().builder().title(title).body(body).show();
    }

    pub async fn auto_select(self: &Arc<Self>) -> Result<()> {
        self.disabled.store(false, Ordering::SeqCst);
        self.clear_pause();
        let _g = self.op.lock().await;
        self.auto_select_locked().await
    }

    async fn auto_select_locked(self: &Arc<Self>) -> Result<()> {
        let fast = self.settings().fast_select;
        self.select_best(fast).await
    }

    /// Перебор стратегий. `fast` — остановиться на первой, прошедшей все проверки;
    /// иначе проверить все и взять лучшую (текущая идёт первой и остаётся при равенстве).
    async fn select_best(self: &Arc<Self>, fast: bool) -> Result<()> {
        self.cancel.store(false, Ordering::SeqCst);
        system::ensure_tcp_timestamps();
        let list = self.candidates();
        let total = list.len() as u32;

        self.stop_engine();
        self.update(|st| {
            st.mode = Mode::Testing;
            st.message = Some("Проверяю, что заблокировано…".into());
            st.progress = Some(Progress { done: 0, total, name: "без обхода".into(), best: None });
        });
        let baseline = tester::run().await;
        self.log.push(format!("Без обхода доступно {}/{}", baseline.passed, baseline.total));
        self.log_failures(&baseline);
        self.update(|st| st.services = baseline.services.clone());

        let mut best: Option<(Strategy, Report)> = None;
        for (i, s) in list.into_iter().enumerate() {
            if self.cancel.load(Ordering::SeqCst) {
                break;
            }
            let best_name = best.as_ref().map(|(b, r)| format!("{} · {}/{}", b.name, r.passed, r.total));
            self.update(|st| {
                st.message = Some(format!("Пробую «{}»", s.name));
                st.progress = Some(Progress { done: i as u32, total, name: s.name.clone(), best: best_name });
            });
            if let Err(e) = self.launch_checked(&s).await {
                self.log.push(format!("✗ {}: {e}", s.name));
                if !self.status().conflicts.is_empty() {
                    break;
                }
                continue;
            }
            let r = tester::run().await;
            self.log.push(format!("{} {} — {}/{} за {} мс", if r.all_ok() { "✓" } else { "·" }, s.name, r.passed, r.total, r.latency_ms));
            self.remember(&s.id, &r);
            self.update(|st| st.services = r.services.clone());
            if !r.all_ok() {
                self.log_failures(&r);
            }
            let done = r.all_ok();
            if best.as_ref().map_or(true, |(_, b)| better(&score_of(&r), &score_of(b))) {
                best = Some((s, r));
            }
            if fast && done {
                break;
            }
        }
        self.stop_engine();

        let cancelled = self.cancel.swap(false, Ordering::SeqCst);
        // «Выключить» во время подбора — не включать лучшую из проверенных.
        if self.off_if_disabled() {
            return Ok(());
        }
        if !self.status().conflicts.is_empty() {
            self.fail(anyhow!("мешает другой обход — остановите его и попробуйте снова"));
            return Ok(());
        }
        let Some((s, r)) = best else {
            if cancelled {
                self.update(|st| {
                    st.mode = Mode::Off;
                    st.message = None;
                    st.progress = None;
                });
            } else {
                self.fail(anyhow!("ни одна стратегия не запустилась — проверьте антивирус"));
            }
            return Ok(());
        };

        if let Err(e) = self.launch_checked(&s).await {
            self.fail(e);
            return Ok(());
        }
        {
            let mut set = self.settings.lock().unwrap();
            set.strategy = Some(s.id.clone());
        }
        self.save_settings();
        let note = if r.passed <= baseline.passed && !baseline.all_ok() {
            Some("Стратегии не улучшили доступ — возможно, сайты блокируют по IP".to_string())
        } else if baseline.all_ok() {
            Some("Блокировок не обнаружено — обход включён на всякий случай".to_string())
        } else {
            None
        };
        self.log.push(format!("★ выбрана «{}» ({}/{})", s.name, r.passed, r.total));
        self.set_on(&s, &r, note);
        Ok(())
    }

    /// Ручной выбор стратегии.
    pub async fn select(self: &Arc<Self>, id: &str) -> Result<()> {
        self.disabled.store(false, Ordering::SeqCst);
        self.clear_pause();
        let _g = self.op.lock().await;
        let s = self.find(id).ok_or_else(|| anyhow!("стратегия не найдена"))?;
        self.update(|st| {
            st.mode = Mode::Starting;
            st.strategy = Some(StrategyRef { id: s.id.clone(), name: s.name.clone() });
            st.message = Some("Запуск…".into());
        });
        system::ensure_tcp_timestamps();
        if let Err(e) = self.launch_checked(&s).await {
            self.fail(e);
            return Ok(());
        }
        self.settings.lock().unwrap().strategy = Some(s.id.clone());
        self.save_settings();
        let r = tester::run().await;
        self.remember(&s.id, &r);
        self.set_on(&s, &r, None);
        Ok(())
    }

    /// Проверка доступности прямо сейчас (с текущей стратегией или без обхода).
    pub async fn check(self: &Arc<Self>) -> Result<Report> {
        let _g = self.op.lock().await;
        let r = tester::run().await;
        let id = self.engine.lock().unwrap().current.clone();
        if let Some(id) = id {
            self.remember(&id, &r);
        }
        self.update(|st| {
            st.services = r.services.clone();
            st.checked_at = Some(now());
        });
        Ok(r)
    }

    fn log_failures(&self, r: &Report) {
        for f in r.results.iter().filter(|x| !x.ok) {
            self.log.push(format!("    ✗ {} — {}", f.url, f.error.as_deref().unwrap_or("ошибка")));
        }
    }

    /// Если обход выключили посреди операции — гасит движок и оставляет «выключено».
    fn off_if_disabled(&self) -> bool {
        if !self.disabled.load(Ordering::SeqCst) {
            return false;
        }
        self.stop_engine();
        self.update(|st| {
            st.mode = Mode::Off;
            st.message = None;
            st.progress = None;
        });
        true
    }

    fn set_on(&self, s: &Strategy, r: &Report, note: Option<String>) {
        if self.off_if_disabled() {
            return;
        }
        self.watchdog_fails.store(0, Ordering::SeqCst);
        self.update(|st| {
            st.mode = Mode::On;
            st.strategy = Some(StrategyRef { id: s.id.clone(), name: s.name.clone() });
            st.services = r.services.clone();
            st.message = note;
            st.progress = None;
            st.checked_at = Some(now());
            st.conflicts.clear();
        });
    }

    fn fail(&self, e: anyhow::Error) {
        if self.off_if_disabled() {
            return;
        }
        self.stop_engine();
        self.log.push(format!("Ошибка: {e}"));
        self.notify("Prosvet: ошибка", &e.to_string());
        self.update(|st| {
            st.mode = Mode::Error;
            st.message = Some(e.to_string());
            st.progress = None;
        });
    }

    // ------------------------------------------------------------ настройки

    // ------------------------------------------------------------ ИИ-сервисы

    /// Включает/выключает умный DNS согласно настройкам и проверяет доступ.
    pub async fn apply_ai(self: &Arc<Self>) {
        let _guard = self.ai_lock.lock().await;
        if self.exiting.load(Ordering::SeqCst) { return; }
        let set = self.settings();
        if !set.ai_unlock {
            self.ai.stop();
            self.update(|st| { st.ai = None; st.ai_history.clear(); });
            return;
        }
        self.update(|st| st.ai = Some(AiState { state: "checking".into(), detail: None }));
        if let Err(e) = self.ai.start(&set.ai_provider, &self.log).await {
            self.log.push(format!("Ошибка: ИИ-сервисы — {e}"));
            self.update(|st| st.ai = Some(AiState { state: "error".into(), detail: Some(e.to_string()) }));
            return;
        }
        self.measure_ai().await;
    }

    pub async fn check_ai(&self) {
        let Ok(_guard) = self.ai_lock.try_lock() else { return };
        if !self.settings().ai_unlock || !self.ai.running() { return; }
        self.update(|st| st.ai = Some(AiState { state: "checking".into(), detail: None }));
        self.measure_ai().await;
    }

    async fn measure_ai(&self) {
        let settings = self.settings();
        let result = self.ai.diagnose(settings.ai_provider == "auto", now()).await;
        let latest = self.settings();
        if !latest.ai_unlock || latest.ai_provider != settings.ai_provider || latest.network_revision != settings.network_revision { return; }
        let (state, detail) = match &result {
            Ok(sample) => {
                let score = sample.score();
                let total = sample.checks.len();
                let state = if score == total { "ok" } else if score == 0 { "unknown" } else { "partial" };
                (state, format!("{} · HTTP 2xx у {score} из {total}", sample.provider))
            }
            Err(err) => ("error", err.to_string()),
        };
        self.log.push(format!("ИИ: {detail}"));
        self.update(|st| {
            st.ai = Some(AiState { state: state.into(), detail: Some(detail) });
            if let Ok(sample) = result {
                st.ai_history.push(sample);
                if st.ai_history.len() > 24 { st.ai_history.remove(0); }
            }
        });
    }

    pub async fn apply_settings(self: &Arc<Self>, mut new: Settings) -> Result<()> {
        let config = self.configuration.lock().await;
        let old = self.settings();
        if new.network_revision != old.network_revision { bail!("Профиль сети изменился. Повторите действие."); }
        // Стратегией и версией управляет только бэкенд.
        new.strategy = old.strategy.clone();
        new.last_version = old.last_version.clone();
        if new.autostart != old.autostart {
            system::set_autostart(new.autostart)?;
        }
        if new.ipset != old.ipset {
            self.write_ipset(new.ipset)?;
        }
        let restart = new.game_filter != old.game_filter || new.ipset != old.ipset;
        let ai_changed = new.ai_unlock != old.ai_unlock || new.ai_provider != old.ai_provider;
        if new.schedule && (!old.schedule || new.schedule_time != old.schedule_time) {
            self.skip_current_schedule(&new);
        }
        *self.settings.lock().unwrap() = new;
        self.save_settings();
        drop(config);
        if ai_changed {
            self.apply_ai().await;
        }
        if restart {
            self.restart_if_running().await?;
        }
        Ok(())
    }

    fn write_ipset(&self, mode: IpsetMode) -> Result<()> {
        let dst = self.paths.lists.join("ipset-all.txt");
        match mode {
            IpsetMode::None => fs::write(dst, IPSET_NONE)?,
            IpsetMode::Any => fs::write(dst, "")?,
            IpsetMode::Loaded => {
                fs::copy(self.paths.lists.join("ipset-all.txt.backup"), dst)?;
            }
        }
        Ok(())
    }

    /// Перезапуск движка с той же стратегией (после смены списков/настроек).
    pub async fn restart_if_running(self: &Arc<Self>) -> Result<()> {
        let _g = self.op.lock().await;
        let id = self.engine.lock().unwrap().current.clone();
        if let Some(s) = id.and_then(|id| self.find(&id)) {
            if let Err(e) = self.launch_checked(&s).await {
                self.fail(e);
            }
        }
        Ok(())
    }

    pub fn resolve_conflicts(&self) {
        let list = self.status().conflicts;
        system::resolve_conflicts(&list);
        self.log.push("Остановлены другие обходы");
        self.update(|st| {
            st.conflicts = system::conflicts(None);
            if st.mode == Mode::Error && st.conflicts.is_empty() {
                st.mode = Mode::Off;
                st.message = None;
            }
        });
    }

    pub fn detect_conflicts(&self) {
        if self.engine.lock().unwrap().current.is_some() {
            return;
        }
        let c = system::conflicts(None);
        self.update(|st| st.conflicts = c);
    }

    // ------------------------------------------------------------ обновление

    pub async fn update_engines(self: &Arc<Self>) -> Result<String> {
        let _g = self.op.lock().await;
        let cur = crate::updater::installed(&self.paths);
        let was = self.status();
        self.update(|st| {
            st.mode = Mode::Updating;
            st.message = Some("Скачиваю обновления…".into());
        });
        let result = async {
            let d = crate::updater::download().await?;
            if d.versions.flowseal == cur.flowseal && d.versions.zapret2 == cur.zapret2 {
                return Ok::<_, anyhow::Error>(format!("Уже последние версии: Flowseal {}, zapret2 {}", cur.flowseal, cur.zapret2));
            }
            let running = self.engine.lock().unwrap().current.clone();
            self.stop_engine();
            crate::updater::install(&self.paths, &d)?;
            if let Some(s) = running.and_then(|id| self.find(&id)) {
                self.launch_checked(&s).await?;
            }
            Ok(format!("Обновлено: Flowseal {}, zapret2 {}", d.versions.flowseal, d.versions.zapret2))
        }
        .await;
        match &result {
            Ok(msg) => {
                self.log.push(msg.clone());
                let running = self.engine.lock().unwrap().current.is_some();
                self.update(|st| {
                    st.mode = if running { Mode::On } else { was.mode.min_off() };
                    st.message = was.message.clone();
                });
            }
            Err(e) => self.fail(anyhow!("обновление не удалось: {e}")),
        }
        result
    }

    // ------------------------------------------------------------ сторож

    pub fn spawn_watchdog(self: &Arc<Self>) {
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                let interval = me.settings().watchdog_interval.max(60);
                tokio::time::sleep(Duration::from_secs(interval)).await;
                if !me.settings().watchdog || me.network_disconnected() {
                    continue;
                }
                if me.status().mode != Mode::On {
                    me.check_ai().await;
                    continue;
                }
                me.watchdog_tick().await;
            }
        });
    }

    async fn watchdog_tick(self: &Arc<Self>) {
        self.check_ai().await;
        self.check_engine_health().await;
    }

    async fn check_engine_health(self: &Arc<Self>) {
        let Ok(_guard) = self.op.try_lock() else { return };
        if self.disabled.load(Ordering::SeqCst) || self.status().mode != Mode::On { return; }
        let id = self.engine.lock().unwrap().current.clone();
        let Some(s) = id.and_then(|id| self.find(&id)) else { return };

        if !self.engine.lock().unwrap().alive() {
            self.log.push("Сторож: движок остановился, перезапускаю");
            if let Err(e) = self.launch_checked(&s).await {
                self.fail(e);
                return;
            }
        }
        let r = tester::run().await;
        self.update(|st| {
            st.services = r.services.clone();
            st.checked_at = Some(now());
        });
        let reference = self.state.lock().unwrap().scores.get(&s.id).cloned();
        let degraded = reference.is_some_and(|p| r.passed + 2 <= p.passed) || r.services_ok() == 0;
        if !degraded || self.network_disconnected() {
            self.watchdog_fails.store(0, Ordering::SeqCst);
            return;
        }
        let n = self.watchdog_fails.fetch_add(1, Ordering::SeqCst) + 1;
        self.log.push(format!("Сторож: доступ ухудшился ({}/{}), попытка {n}", r.passed, r.total));
        if n >= 2 {
            if self.disabled.load(Ordering::SeqCst) || self.status().mode != Mode::On { return; }
            self.log.push("Сторож: подбираю новую стратегию");
            let _ = self.auto_select_locked().await;
            let st = self.status();
            if let (Mode::On, Some(s)) = (st.mode, st.strategy) {
                self.notify("Prosvet сменил стратегию", &format!("Провайдер что-то поменял — теперь работает «{}»", s.name));
            }
        }
    }

    // ------------------------------------------------------------ расписание

    pub fn spawn_scheduler(self: &Arc<Self>) {
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                me.scheduler_tick().await;
            }
        });
    }

    /// Расписание только что включили или сдвинули на уже прошедшее время —
    /// не запускать подбор немедленно, первый раз будет в следующий срок.
    fn skip_current_schedule(&self, set: &Settings) {
        let Some(target) = schedule::parse_hm(&set.schedule_time) else { return };
        let mut st = self.state.lock().unwrap();
        if let Some(day) = schedule::due(schedule::local_now(), target, st.last_scheduled) {
            st.last_scheduled = Some(day);
            settings::save(&self.paths.state, &*st);
        }
    }

    async fn scheduler_tick(self: &Arc<Self>) {
        let set = self.settings();
        if !set.schedule {
            return;
        }
        let Some(target) = schedule::parse_hm(&set.schedule_time) else { return };
        let last = self.state.lock().unwrap().last_scheduled;
        let Some(day) = schedule::due(schedule::local_now(), target, last) else { return };
        match self.status().mode {
            // идёт подбор или обновление — попробуем через минуту
            Mode::Starting | Mode::Testing | Mode::Updating => return,
            Mode::On => {}
            // обход выключен — на сегодня пропускаем, чтобы не включиться самому
            _ => {
                self.mark_scheduled(day);
                return;
            }
        }
        self.mark_scheduled(day);
        self.log.push(format!("Расписание: подбор в {}", set.schedule_time));

        if set.schedule_update {
            if let Err(e) = self.update_engines().await {
                self.log.push(format!("Расписание: обновить движки не удалось — {e}"));
            }
            if self.status().mode != Mode::On {
                return;
            }
        }

        let _g = self.op.lock().await;
        // Нет сети вовсе — перебор ничего не даст, а стратегию может сменить зря.
        let r = tester::run().await;
        if r.passed == 0 {
            self.log.push("Расписание: сеть недоступна, подбор отложен до завтра");
            return;
        }
        let before = self.status().strategy.map(|s| s.id);
        let _ = self.select_best(false).await;
        let st = self.status();
        if let (Mode::On, Some(s)) = (st.mode, st.strategy) {
            if before.as_deref() != Some(s.id.as_str()) {
                self.notify("Prosvet нашёл стратегию лучше", &format!("Теперь работает «{}»", s.name));
            }
        }
    }

    fn mark_scheduled(&self, day: i64) {
        let mut st = self.state.lock().unwrap();
        st.last_scheduled = Some(day);
        settings::save(&self.paths.state, &*st);
    }

    // ------------------------------------------------------------ самообновление

    /// Проверяет новую версию Prosvet и показывает её в статусе.
    pub async fn check_app_update(&self) -> Result<Option<AppUpdate>> {
        if self.installing.load(Ordering::SeqCst) {
            return Ok(self.status().app_update);
        }
        let found = appupdate::check().await?;
        let known = self.status().app_update.map(|u| u.version);
        if let Some(u) = &found {
            if known.as_deref() != Some(u.version.as_str()) {
                self.log.push(format!("Доступна новая версия Prosvet {}", u.version));
                self.notify(&format!("Доступен Prosvet {}", u.version), "Откройте Prosvet, чтобы обновиться в один клик");
            }
        }
        self.update(|st| st.app_update = found.clone());
        Ok(found)
    }

    /// Скачивает и запускает установщик. При успехе приложение нужно сразу закрыть.
    pub async fn install_app_update(self: &Arc<Self>) -> Result<()> {
        if self.installing.swap(true, Ordering::SeqCst) {
            bail!("обновление уже устанавливается");
        }
        let result = async {
            let u = self.status().app_update.ok_or_else(|| anyhow!("новых версий нет"))?;
            self.log.push(format!("Скачиваю Prosvet {}", u.version));
            let set_progress = |p: u8| {
                self.update(|st| {
                    if let Some(a) = st.app_update.as_mut() {
                        a.progress = Some(p);
                    }
                })
            };
            let installer = appupdate::download(&u, &self.paths.update, set_progress).await?;
            self.log.push("Установщик проверен (SHA-256), запускаю установку");
            // Дождаться конца текущей операции (подбор прервётся сам).
            self.cancel();
            let _g = self.op.lock().await;
            appupdate::launch(&installer)
        }
        .await;
        if let Err(e) = &result {
            self.installing.store(false, Ordering::SeqCst);
            self.log.push(format!("Ошибка: обновление Prosvet — {e}"));
            self.update(|st| {
                if let Some(a) = st.app_update.as_mut() {
                    a.progress = None;
                }
            });
        }
        result
    }

    /// При запуске (через полминуты, когда поднимется обход) и затем раз в 12 часов.
    pub fn spawn_app_update_checker(self: &Arc<Self>) {
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            loop {
                if me.settings().app_update_check {
                    if let Err(e) = me.check_app_update().await {
                        me.log.push(format!("Проверка обновлений Prosvet не удалась: {e}"));
                    }
                }
                tokio::time::sleep(Duration::from_secs(12 * 3600)).await;
            }
        });
    }

    pub fn dismiss_updated(&self) {
        self.update(|st| st.updated_to = None);
    }

    pub fn shutdown(&self) {
        self.exiting.store(true, Ordering::SeqCst);
        self.disabled.store(true, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        self.stop_engine();
        self.ai.stop();
    }
}

impl Mode {
    fn min_off(self) -> Mode {
        match self {
            Mode::On | Mode::Starting | Mode::Testing | Mode::Updating => Mode::Off,
            m => m,
        }
    }
}
