use super::*;
use crate::settings::GameFilter;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Network {
    key: String,
    name: String,
}

fn identify(id: &str, name: String) -> Option<Network> {
    if id.trim().is_empty() { return None; }
    Some(Network { key: format!("{:x}", Sha256::digest(id.as_bytes())), name })
}

#[cfg(windows)]
fn current() -> Option<Network> {
    use windows::Networking::Connectivity::NetworkInformation;
    let profile = NetworkInformation::GetInternetConnectionProfile().ok()?;
    let id = profile.NetworkAdapter().ok()?.NetworkItem().ok()?.NetworkId().ok()?;
    if id == windows::core::GUID::zeroed() { return None; }
    identify(&format!("{id:?}"), profile.ProfileName().ok()?.to_string())
}

#[cfg(not(windows))]
fn current() -> Option<Network> {
    let output = std::process::Command::new("nmcli")
        .args(["-w", "2", "-t", "-e", "no", "-f", "TYPE,UUID,NAME", "connection", "show", "--active"])
        .output().ok()?;
    let data = String::from_utf8_lossy(&output.stdout);
    for line in data.lines() {
        let mut fields = line.splitn(3, ':');
        if matches!(fields.next(), Some("802-11-wireless" | "802-3-ethernet" | "gsm" | "wifi" | "ethernet")) {
            return identify(fields.next()?, fields.next()?.to_owned());
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Profile {
    strategy: Option<String>,
    game_filter: GameFilter,
    ipset: IpsetMode,
    ai_unlock: bool,
    ai_provider: String,
}

impl Profile {
    fn capture(s: &Settings) -> Self {
        Self { strategy: s.strategy.clone(), game_filter: s.game_filter, ipset: s.ipset,
            ai_unlock: s.ai_unlock, ai_provider: s.ai_provider.clone() }
    }

    fn apply(&self, s: &mut Settings) {
        s.strategy = self.strategy.clone();
        s.game_filter = self.game_filter;
        s.ipset = self.ipset;
        s.ai_unlock = self.ai_unlock;
        s.ai_provider = self.ai_provider.clone();
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct NetworkInfo {
    pub(super) name: Option<String>,
    saved: bool,
    pub(super) count: usize,
    revision: u64,
    revision_time: Option<u64>,
}

#[derive(Clone)]
pub(super) struct Book {
    active: Option<Network>,
    base: Profile,
    entries: BTreeMap<String, Profile>,
    revision_time: Option<u64>,
}

impl Book {
    pub(super) fn load(paths: &Paths, s: &mut Settings) -> Self {
        let book = Self {
            active: current(), base: Profile::capture(s),
            entries: settings::load(&paths.data.join("networks.json")), revision_time: None,
        };
        s.network_revision = 0;
        book.selected().apply(s);
        book
    }

    fn saved(&self) -> bool {
        self.active.as_ref().is_some_and(|n| self.entries.contains_key(&n.key))
    }

    fn selected(&self) -> &Profile {
        self.active.as_ref().and_then(|n| self.entries.get(&n.key)).unwrap_or(&self.base)
    }

    pub(super) fn info(&self, revision: u64) -> NetworkInfo {
        NetworkInfo { name: self.active.as_ref().map(|n| n.name.clone()), saved: self.saved(),
            count: self.entries.len(), revision, revision_time: self.revision_time }
    }

    // Настройки профиля не должны становиться общими при перезапуске.
    pub(super) fn persist_active(&mut self, s: &Settings, paths: &Paths) -> Result<()> {
        if self.saved() && self.selected() != &Profile::capture(s) {
            let key = self.active.as_ref().unwrap().key.clone();
            let mut next = self.clone();
            next.entries.insert(key, Profile::capture(s));
            next.write(paths)?;
            *self = next;
        }
        Ok(())
    }

    fn write(&self, paths: &Paths) -> Result<()> {
        let path = paths.data.join("networks.json");
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.entries)?)?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    pub(super) fn global(&mut self, s: &Settings) -> Settings {
        if !self.saved() { self.base = Profile::capture(s); }
        let mut global = s.clone();
        self.base.apply(&mut global);
        global.network_revision = 0;
        global
    }
}

fn should_restart(mode: Mode, paused: bool, disabled: bool, conflicts: bool) -> bool {
    mode == Mode::On && !paused && !disabled && !conflicts
}

#[derive(Default)]
struct Detector {
    pending: Option<Network>,
    interrupted: bool,
    last: u64,
}

impl Detector {
    fn ready(&mut self, detected: Option<Network>, active: Option<&Network>, time: u64) -> bool {
        if self.last != 0 && time.saturating_sub(self.last) >= 30 { self.interrupted = true; }
        self.last = time;
        let Some(net) = detected else {
            self.interrupted = true;
            self.pending = None;
            return false;
        };
        if !self.interrupted && Some(&net) == active {
            self.pending = None;
            return false;
        }
        if self.pending.as_ref() != Some(&net) {
            self.pending = Some(net);
            return false;
        }
        self.pending = None;
        self.interrupted = false;
        true
    }
}

impl Controller {
    pub(super) fn network_disconnected(&self) -> bool {
        let known = self.network.lock().unwrap().active.is_some();
        known && self.status.lock().unwrap().network.name.is_none()
    }

    pub fn spawn_network_monitor(self: &Arc<Self>) {
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut detector = Detector { last: now(), ..Default::default() };
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if me.exiting.load(Ordering::SeqCst) { return; }
                let detected = tokio::task::spawn_blocking(current).await.unwrap_or_default();
                let active = me.network.lock().unwrap().active.clone();
                if detected.is_none() {
                    if me.status().network.name.is_some() { me.update(|s| s.network.name = None); }
                }
                if detector.ready(detected, active.as_ref(), now()) {
                    if let Err(e) = me.change_network(None).await {
                        me.log.push(format!("Сеть: {e}"));
                    }
                    detector.last = now();
                }
            }
        });
    }

    pub async fn change_network(self: &Arc<Self>, action: Option<(bool, u64)>) -> Result<()> {
        let guard = self.op.lock().await;
        let config = self.configuration.lock().await;
        let net = tokio::task::spawn_blocking(current).await?.ok_or_else(|| anyhow!("Сеть недоступна"))?;
        if self.exiting.load(Ordering::SeqCst) { return Ok(()); }
        let old = self.settings();
        let mut book = self.network.lock().unwrap().clone();
        let switched = book.active.as_ref() != Some(&net);
        if let Some((save, revision)) = action {
            if switched || revision != old.network_revision { bail!("Сеть изменилась, повторите действие"); }
            if save {
                book.entries.insert(net.key.clone(), Profile::capture(&old));
            } else {
                book.entries.remove(&net.key);
            }
        }
        book.active = Some(net);
        let mut new = old.clone();
        if switched || matches!(action, Some((false, _))) { book.selected().apply(&mut new); }
        if new.ipset != old.ipset { self.write_ipset(new.ipset)?; }
        if action.is_some() {
            if let Err(e) = book.write(&self.paths) {
                if new.ipset != old.ipset { self.write_ipset(old.ipset)?; }
                return Err(e);
            }
        }
        let recovery = action.is_none() && new.network_recovery;
        if recovery { book.revision_time = Some(now()); }
        if switched || action.is_some() { new.network_revision += 1; }
        let info = book.info(new.network_revision);
        *self.network.lock().unwrap() = book;
        *self.settings.lock().unwrap() = new.clone();
        self.save_settings();
        self.update(|s| s.network = info);
        let _ = self.app.emit("network-settings", &new);
        let ai_changed = old.ai_unlock != new.ai_unlock || old.ai_provider != new.ai_provider;
        let changed = old.strategy != new.strategy || old.game_filter != new.game_filter || old.ipset != new.ipset;
        if switched {
            self.update(|s| {
                s.ai_history.clear();
                s.services.clear();
                s.checked_at = None;
                if s.mode == Mode::Off { s.strategy = None; }
            });
        }
        if recovery || changed {
            let status = self.status();
            if should_restart(status.mode, status.paused_until.is_some(), self.disabled.load(Ordering::SeqCst), !status.conflicts.is_empty()) {
                self.log.push("Сеть: проверяю подключение");
                self.watchdog_fails.store(0, Ordering::SeqCst);
                if changed || !self.engine.lock().unwrap().alive() {
                    if let Some(strategy) = new.strategy.as_ref().and_then(|id| self.find(id)) {
                        if let Err(e) = self.launch_checked(&strategy).await {
                            if !self.off_if_disabled() { self.fail(e); }
                        } else if !self.off_if_disabled() {
                            let report = tester::run().await;
                            self.set_on(&strategy, &report, None);
                        }
                    } else if !self.disabled.load(Ordering::SeqCst) {
                        self.auto_select_locked().await?;
                    }
                }
            }
        }
        drop(guard);
        drop(config);
        if ai_changed || ((recovery || switched || matches!(self.status().ai, Some(AiState { ref state, .. }) if state == "checking")) && new.ai_unlock) { self.apply_ai().await; }
        if recovery && self.status().mode == Mode::On && !changed {
            self.check_engine_health().await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_keep_defaults() {
        let s: Settings = serde_json::from_str(r#"{"watchdog":false,"theme":"dark"}"#).unwrap();
        assert_eq!(s.theme, "dark");
        assert!(!s.watchdog);
        assert!(s.network_recovery);
        assert_eq!(s.network_revision, 0);
    }

    #[test]
    fn profiles_do_not_leak_into_global_settings() {
        let office = identify("office-guid", "WiFi".into()).unwrap();
        let home = identify("home-guid", "WiFi".into()).unwrap();
        assert_ne!(office.key, home.key);
        let mut s = Settings::default();
        let mut book = Book { base: Profile::capture(&s), entries: BTreeMap::new(),
            active: Some(home.clone()), revision_time: None };
        s.ai_provider = "magicdns".into();
        s.strategy = Some("home-strategy".into());
        s.game_filter = GameFilter::Udp;
        s.ipset = IpsetMode::Loaded;
        s.theme = "light".into();
        book.entries.insert(home.key.clone(), Profile::capture(&s));
        let json = serde_json::to_string(&book.entries).unwrap();
        assert!(!json.contains("WiFi") && !json.contains("home-guid"));
        let global = book.global(&s);
        assert_eq!(global.strategy, None);
        assert_eq!(global.theme, "light");
        book.active = Some(office);
        book.selected().apply(&mut s);
        assert_eq!(s.ai_provider, "auto");
        assert_eq!(s.ipset, IpsetMode::None);
        book.active = Some(home);
        book.selected().apply(&mut s);
        assert_eq!(s.game_filter, GameFilter::Udp);
        assert_eq!(s.ai_provider, "magicdns");
        assert_eq!(s.strategy.as_deref(), Some("home-strategy"));
        assert_eq!(s.theme, "light");
    }

    #[test]
    fn stable_change_reconnect_and_sleep_fire_once() {
        let a = identify("a", "A".into());
        let b = identify("b", "B".into());
        let mut d = Detector::default();
        assert!(!d.ready(b.clone(), a.as_ref(), 5));
        assert!(!d.ready(a.clone(), a.as_ref(), 10));
        assert!(!d.ready(b.clone(), a.as_ref(), 15));
        assert!(d.ready(b.clone(), a.as_ref(), 20));
        assert!(!d.ready(b.clone(), b.as_ref(), 25));
        assert!(!d.ready(None, b.as_ref(), 30));
        assert!(!d.ready(b.clone(), b.as_ref(), 35));
        assert!(d.ready(b.clone(), b.as_ref(), 40));
        assert!(!d.ready(b.clone(), b.as_ref(), 120));
        assert!(d.ready(b.clone(), b.as_ref(), 125));
        assert!(!d.ready(b.clone(), b.as_ref(), 130));
    }

    #[test]
    fn recovery_respects_intent() {
        assert!(should_restart(Mode::On, false, false, false));
        for mode in [Mode::Off, Mode::Testing, Mode::Error, Mode::Updating, Mode::Starting] {
            assert!(!should_restart(mode, false, false, false));
        }
        assert!(!should_restart(Mode::On, true, false, false));
        assert!(!should_restart(Mode::On, false, true, false));
        assert!(!should_restart(Mode::On, false, false, true));
    }

    #[test]
    #[ignore = "Нужно активное подключение"]
    fn live_network_identity() {
        let first = current().expect("Сеть не определена");
        assert_eq!(first.key.len(), 64);
        assert!(!first.name.is_empty());
        assert!(current().is_some_and(|net| net == first));
    }
}
