use anyhow::{Context, Result, bail};
use evdev::{AttributeSet, Device, EventType, InputEvent, KeyCode, uinput::VirtualDevice};
use serde_json::Value;
use std::{
    collections::HashMap,
    env, fs,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::{fs::FileTypeExt, io::AsRawFd},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

#[allow(dead_code)]
pub const DEFAULT_TAP_MAX_MS: u64 = 350;
#[allow(dead_code)]
pub const DEFAULT_DOUBLE_TAP_MS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldState {
    Idle,
    Holding,
    PendingDouble,
    Locked,
    WaitRelease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldAction {
    Start,
    Stop,
    Locked,
}

/// Wispr-style push-to-talk + double-tap hands-free controller.
/// Matches `hold.py`:
/// - Hold >= `tap_max` -> stops immediately on release.
/// - Short tap < `tap_max` -> enters `PendingDouble` for `double_tap_window`.
/// - Second tap within window -> latches `Locked` (hands-free) until a single tap stops it.
/// - External cancel / recording end while active -> resets to `Idle`.
pub struct HoldController {
    tap_max: Duration,
    double_tap_window: Duration,
    state: HoldState,
    pressed_at: Option<Instant>,
    pending_stop_at: Option<Instant>,
}

impl HoldController {
    pub fn from_env() -> Self {
        let saved = crate::settings::path()
            .ok()
            .and_then(|p| crate::settings::Config::load(&p).ok())
            .unwrap_or_default();
        let tap_ms = env::var("VELO_TAP_MAX_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(saved.tap_max_ms);
        let double_ms = env::var("VELO_DOUBLE_TAP_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(saved.double_tap_ms);
        Self::new(
            Duration::from_millis(tap_ms),
            Duration::from_millis(double_ms),
        )
    }

    pub fn new(tap_max: Duration, double_tap_window: Duration) -> Self {
        Self {
            tap_max,
            double_tap_window,
            state: HoldState::Idle,
            pressed_at: None,
            pending_stop_at: None,
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> HoldState {
        self.state
    }

    pub fn next_timeout(&self, now: Instant, default: Duration) -> Duration {
        if self.state == HoldState::PendingDouble
            && let Some(at) = self.pending_stop_at
        {
            return at
                .saturating_duration_since(now)
                .max(Duration::from_millis(10))
                .min(default);
        }
        default
    }

    pub fn tick(
        &mut self,
        now: Instant,
        recording_active: bool,
        emit: &mut impl FnMut(HoldAction),
    ) {
        if !recording_active
            && matches!(
                self.state,
                HoldState::Holding | HoldState::PendingDouble | HoldState::Locked
            )
        {
            self.state = HoldState::Idle;
            self.pending_stop_at = None;
            return;
        }
        if self.state == HoldState::PendingDouble
            && let Some(at) = self.pending_stop_at
            && now >= at
        {
            self.state = HoldState::Idle;
            self.pending_stop_at = None;
            emit(HoldAction::Stop);
        }
    }

    pub fn on_key(
        &mut self,
        down: bool,
        now: Instant,
        recording_active: bool,
        emit: &mut impl FnMut(HoldAction),
    ) {
        self.tick(now, recording_active, emit);
        let active_after_tick = recording_active
            && matches!(
                self.state,
                HoldState::Holding | HoldState::PendingDouble | HoldState::Locked
            );
        if down {
            match self.state {
                HoldState::Locked => {
                    self.state = HoldState::WaitRelease;
                    self.pending_stop_at = None;
                    emit(HoldAction::Stop);
                }
                HoldState::PendingDouble if active_after_tick => {
                    self.state = HoldState::Locked;
                    self.pending_stop_at = None;
                    emit(HoldAction::Locked);
                }
                HoldState::Idle if !active_after_tick => {
                    self.pressed_at = Some(now);
                    self.pending_stop_at = None;
                    self.state = HoldState::Holding;
                    emit(HoldAction::Start);
                }
                _ => {}
            }
        } else {
            match self.state {
                HoldState::WaitRelease => {
                    self.state = HoldState::Idle;
                }
                HoldState::Locked => {
                    // Ignore release of the second tap while hands-free mode is active.
                }
                HoldState::Holding => {
                    let held = self
                        .pressed_at
                        .map(|t| now.saturating_duration_since(t))
                        .unwrap_or(self.tap_max);
                    if !self.double_tap_window.is_zero() && held < self.tap_max {
                        self.state = HoldState::PendingDouble;
                        self.pending_stop_at = Some(now + self.double_tap_window);
                    } else {
                        self.state = HoldState::Idle;
                        self.pending_stop_at = None;
                        emit(HoldAction::Stop);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn reset(&mut self, emit: &mut impl FnMut(HoldAction)) {
        let was_active = matches!(
            self.state,
            HoldState::Holding | HoldState::PendingDouble | HoldState::Locked
        );
        self.state = HoldState::Idle;
        self.pending_stop_at = None;
        if was_active {
            emit(HoldAction::Stop);
        }
    }
}

// ---------------------------------------------------------------------------
// Wayland / Niri environment recovery
// ---------------------------------------------------------------------------

fn is_socket(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

fn wayland_socket_valid(display: Option<&str>, runtime_dir: &Path) -> bool {
    let Some(display) = display.filter(|s| !s.is_empty()) else {
        return false;
    };
    let candidate = Path::new(display);
    let full = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        runtime_dir.join(candidate)
    };
    is_socket(&full)
}

fn systemd_user_env() -> HashMap<String, String> {
    let output = match Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return HashMap::new(),
    };
    let mut map = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn newest_matching_socket(runtime_dir: &Path, predicate: impl Fn(&str) -> bool) -> Option<PathBuf> {
    let entries = fs::read_dir(runtime_dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !predicate(&name_str) {
            continue;
        }
        let path = entry.path();
        if !is_socket(&path) {
            continue;
        }
        let mtime = fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(best_t, _)| mtime > *best_t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

fn resolve_wayland_env(
    mut env_map: HashMap<String, String>,
    runtime_dir: &Path,
    refresh: bool,
    systemd_env_fn: impl FnOnce() -> HashMap<String, String>,
) -> HashMap<String, String> {
    env_map
        .entry("XDG_RUNTIME_DIR".into())
        .or_insert_with(|| runtime_dir.to_string_lossy().into_owned());

    let mut wayland_ok = !refresh
        && wayland_socket_valid(
            env_map.get("WAYLAND_DISPLAY").map(String::as_str),
            runtime_dir,
        );
    let mut niri_ok = !refresh
        && env_map
            .get("NIRI_SOCKET")
            .filter(|s| !s.is_empty())
            .is_some_and(|p| is_socket(Path::new(p)));

    if !wayland_ok || !niri_ok {
        let sys_env = systemd_env_fn();
        for var in ["DISPLAY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE"] {
            if let Some(val) = sys_env.get(var).filter(|s| !s.is_empty())
                && (refresh || !env_map.get(var).is_some_and(|s| !s.is_empty()))
            {
                env_map.insert(var.into(), val.clone());
            }
        }
        if !wayland_ok
            && let Some(val) = sys_env.get("WAYLAND_DISPLAY")
            && wayland_socket_valid(Some(val.as_str()), runtime_dir)
        {
            env_map.insert("WAYLAND_DISPLAY".into(), val.clone());
            wayland_ok = true;
        }
        if !niri_ok
            && let Some(val) = sys_env.get("NIRI_SOCKET").filter(|s| !s.is_empty())
            && is_socket(Path::new(val))
        {
            env_map.insert("NIRI_SOCKET".into(), val.clone());
            niri_ok = true;
        }
    }

    if !wayland_ok
        && let Some(path) = newest_matching_socket(runtime_dir, |name| {
            name.starts_with("wayland-") && !name.ends_with(".lock")
        })
        && let Some(name) = path.file_name()
    {
        env_map.insert(
            "WAYLAND_DISPLAY".into(),
            name.to_string_lossy().into_owned(),
        );
    }

    if !niri_ok
        && let Some(path) = newest_matching_socket(runtime_dir, |name| {
            name.starts_with("niri.") && name.ends_with(".sock")
        })
    {
        env_map.insert("NIRI_SOCKET".into(), path.to_string_lossy().into_owned());
    }

    env_map
}

pub fn wayland_env(refresh: bool) -> HashMap<String, String> {
    let base: HashMap<String, String> = env::vars().collect();
    let runtime_dir = base
        .get("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    resolve_wayland_env(base, &runtime_dir, refresh, systemd_user_env)
}

pub fn focused_window() -> Option<Value> {
    for refresh in [false, true] {
        let env_map = wayland_env(refresh);
        let output = Command::new("niri")
            .args(["msg", "-j", "focused-window"])
            .stderr(Stdio::null())
            .envs(&env_map)
            .output()
            .ok();
        let Some(output) = output else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        if let Ok(window) = serde_json::from_slice::<Value>(&output.stdout)
            && window.get("id").and_then(|v| v.as_u64()).is_some()
        {
            return Some(window);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Resilient keyd virtual keyboard listener with double-tap controller
// ---------------------------------------------------------------------------

fn find_keyd_device() -> Option<Device> {
    evdev::enumerate().map(|(_, d)| d).find(|d| {
        d.name() == Some("keyd virtual keyboard")
            && d.supported_keys()
                .is_some_and(|keys| keys.contains(KeyCode::KEY_F24))
    })
}

/// Continuously listen to `keyd virtual keyboard` F24 events, automatically
/// reconnecting if keyd restarts, while driving `HoldController` timers via `poll()`.
pub fn listen_controller(
    mut is_recording_active: impl FnMut() -> bool,
    mut on_action: impl FnMut(HoldAction),
) -> Result<()> {
    let mut controller = HoldController::from_env();
    let mut announced_missing = false;

    loop {
        controller.tick(Instant::now(), is_recording_active(), &mut on_action);
        let Some(mut device) = find_keyd_device() else {
            if !announced_missing {
                eprintln!("Velo native: waiting for keyd virtual keyboard...");
                announced_missing = true;
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        if announced_missing {
            eprintln!("Velo native: reconnected to keyd virtual keyboard");
            announced_missing = false;
        }
        if let Err(err) = device.set_nonblocking(true) {
            eprintln!("Velo native: keyd nonblocking failed ({err}); retrying");
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }

        loop {
            let now = Instant::now();
            controller.tick(now, is_recording_active(), &mut on_action);
            let timeout = controller.next_timeout(now, Duration::from_millis(250));
            let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;

            let mut pfd = libc::pollfd {
                fd: device.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("Velo native: keyd poll error ({err}); reconnecting");
                break;
            }
            if rc == 0 {
                continue;
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                eprintln!("Velo native: keyd device disconnected; reconnecting");
                break;
            }

            match device.fetch_events() {
                Ok(events) => {
                    for key in events {
                        if key.event_type() == EventType::KEY
                            && key.code() == KeyCode::KEY_F24.code()
                        {
                            let event_now = Instant::now();
                            match key.value() {
                                1 => controller.on_key(
                                    true,
                                    event_now,
                                    is_recording_active(),
                                    &mut on_action,
                                ),
                                0 => controller.on_key(
                                    false,
                                    event_now,
                                    is_recording_active(),
                                    &mut on_action,
                                ),
                                _ => {}
                            }
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(err) => {
                    eprintln!("Velo native: keyd read error ({err}); reconnecting");
                    break;
                }
            }
        }

        controller.reset(&mut on_action);
        std::thread::sleep(Duration::from_secs(1));
    }
}

// ---------------------------------------------------------------------------
// Clipboard + persistent uinput paste
// ---------------------------------------------------------------------------

pub struct Delivery {
    pub pasted: bool,
    pub reason: &'static str,
    pub checked_windows: Vec<Option<u64>>,
}

fn window_id(window: &Option<Value>) -> Option<u64> {
    window.as_ref()?.get("id")?.as_u64()
}

fn denied(target: Option<u64>, current: Option<u64>) -> Option<&'static str> {
    match (target, current) {
        (None, _) => Some("target_window_unknown"),
        (_, None) => Some("current_window_unknown"),
        (Some(a), Some(b)) if a != b => Some("window_changed"),
        _ => None,
    }
}

fn temp_stderr_file() -> Option<fs::File> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let path = runtime.join(format!(
        ".velo-wl-copy-{}-{}.err",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let file = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .ok()?;
    let _ = fs::remove_file(&path);
    Some(file)
}

/// Copy text to Wayland clipboard via stdin without piping stderr (wl-copy forks
/// a background daemon that inherits stderr) and never leaking text in errors.
pub fn copy_text(text: &str) -> Result<()> {
    let mut last_err = String::from("Clipboard copy failed");
    for attempt in 0..3 {
        let env_map = wayland_env(attempt > 0);
        let mut err_file = temp_stderr_file();
        let stderr_cfg = err_file
            .as_ref()
            .and_then(|f| f.try_clone().ok())
            .map(Stdio::from)
            .unwrap_or_else(Stdio::null);
        let mut copy = match Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(stderr_cfg)
            .envs(&env_map)
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                last_err = format!("Failed to spawn wl-copy: {err}");
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(150 * (attempt as u64 + 1)));
                }
                continue;
            }
        };
        if let Some(mut stdin) = copy.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        match copy.wait() {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                let mut detail = String::new();
                if let Some(f) = err_file.as_mut() {
                    let _ = f.seek(SeekFrom::Start(0));
                    let mut buf = [0u8; 256];
                    if let Ok(n) = f.read(&mut buf) {
                        detail = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                    }
                }
                last_err = if detail.is_empty() {
                    format!("Clipboard copy failed (status {status})")
                } else {
                    format!("Clipboard copy failed (status {status}: {detail})")
                };
            }
            Err(err) => {
                last_err = format!("Clipboard wait failed: {err}");
            }
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(150 * (attempt as u64 + 1)));
        }
    }
    bail!("{last_err}")
}

fn uinput_pool() -> &'static Mutex<Option<VirtualDevice>> {
    static DEVICE: OnceLock<Mutex<Option<VirtualDevice>>> = OnceLock::new();
    DEVICE.get_or_init(|| Mutex::new(None))
}

fn create_paste_device() -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::KEY_LEFTCTRL);
    keys.insert(KeyCode::KEY_LEFTSHIFT);
    keys.insert(KeyCode::KEY_V);
    let device = VirtualDevice::builder()?
        .name("Velo native paste")
        .with_keys(&keys)?
        .build()?;
    // Give libinput/compositor time to register the new virtual keyboard once.
    std::thread::sleep(Duration::from_millis(150));
    Ok(device)
}

/// Pre-create the persistent virtual keyboard at daemon start so the first paste
/// has zero registration delay.
pub fn warm_uinput() -> Result<()> {
    let mut guard = uinput_pool()
        .lock()
        .map_err(|_| anyhow::anyhow!("uinput lock poisoned"))?;
    if guard.is_none() {
        *guard = Some(create_paste_device()?);
    }
    Ok(())
}

fn emit_paste_keys(terminal: bool) -> Result<()> {
    let mut pressed = vec![KeyCode::KEY_LEFTCTRL];
    if terminal {
        pressed.push(KeyCode::KEY_LEFTSHIFT);
    }
    pressed.push(KeyCode::KEY_V);
    let press_events: Vec<_> = pressed
        .iter()
        .map(|k| InputEvent::new(EventType::KEY.0, k.code(), 1))
        .collect();
    let release_events: Vec<_> = pressed
        .iter()
        .rev()
        .map(|k| InputEvent::new(EventType::KEY.0, k.code(), 0))
        .collect();

    let mut guard = uinput_pool()
        .lock()
        .map_err(|_| anyhow::anyhow!("uinput lock poisoned"))?;
    for attempt in 0..2 {
        if guard.is_none() {
            *guard = Some(create_paste_device()?);
        }
        let device = guard.as_mut().unwrap();
        let res = (|| -> std::io::Result<()> {
            device.emit(&press_events)?;
            std::thread::sleep(Duration::from_millis(10));
            device.emit(&release_events)?;
            Ok(())
        })();
        match res {
            Ok(()) => return Ok(()),
            Err(err) if attempt == 0 => {
                eprintln!("Velo native: persistent uinput emit failed ({err}); recreating");
                *guard = None;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

pub fn paste(text: &str, target: &Option<Value>, cancelled: &AtomicBool) -> Result<Delivery> {
    let mut delivery = Delivery {
        pasted: false,
        reason: "cancelled",
        checked_windows: Vec::new(),
    };
    if cancelled.load(Ordering::Relaxed) {
        return Ok(delivery);
    }
    copy_text(text)?;
    let window = focused_window();
    let target_id = window_id(target);
    delivery.checked_windows.push(window_id(&window));
    if let Some(reason) = denied(target_id, window_id(&window)) {
        delivery.reason = reason;
        return Ok(delivery);
    }
    let window = window.unwrap();
    let terminal = matches!(
        window["app_id"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .as_str(),
        "kitty"
            | "alacritty"
            | "com.mitchellh.ghostty"
            | "org.gnome.terminal"
            | "foot"
            | "wezterm"
            | "org.wezfurlong.wezterm"
            | "konsole"
            | "org.kde.konsole"
            | "rio"
    );
    if cancelled.load(Ordering::Relaxed) {
        return Ok(delivery);
    }
    emit_paste_keys(terminal)?;
    delivery.pasted = true;
    delivery.reason = "keys_sent";
    Ok(delivery)
}

pub fn check_input() -> Result<()> {
    let device: Device = find_keyd_device().context("keyd virtual keyboard not readable")?;
    println!("Keyboard: {}", device.name().unwrap_or("unknown"));
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .context("No access to /dev/uinput")?;
    println!("uinput: writable");
    Ok(())
}

fn binary_in_path(name: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| {
        let full = dir.join(name);
        fs::metadata(&full).is_ok_and(|m| m.is_file())
    })
}

pub fn doctor_environment() {
    let env_map = wayland_env(false);
    let wl = env_map
        .get("WAYLAND_DISPLAY")
        .map(String::as_str)
        .unwrap_or("missing");
    let niri_sock = env_map
        .get("NIRI_SOCKET")
        .map(String::as_str)
        .unwrap_or("missing");
    let wl_copy = if binary_in_path("wl-copy") {
        "ok"
    } else {
        "missing"
    };
    let niri_bin = if binary_in_path("niri") {
        "ok"
    } else {
        "missing"
    };
    let focus_ok = focused_window().is_some();
    println!(
        "Wayland: WAYLAND_DISPLAY={wl}, wl-copy={wl_copy}; Niri: bin={niri_bin}, socket={}, focused_window={}",
        if niri_sock == "missing" {
            "missing"
        } else {
            "ok"
        },
        if focus_ok { "ok" } else { "unavailable" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn focus_decision_explains_unknown_changed_and_same_windows() {
        assert_eq!(denied(None, None), Some("target_window_unknown"));
        assert_eq!(denied(Some(20), None), Some("current_window_unknown"));
        assert_eq!(denied(Some(20), Some(21)), Some("window_changed"));
        assert_eq!(denied(Some(20), Some(20)), None);
    }

    #[test]
    fn pre_cancelled_delivery_does_not_touch_clipboard_or_keyboard() {
        let cancelled = AtomicBool::new(true);
        let result = paste("do not paste", &None, &cancelled).unwrap();
        assert!(!result.pasted);
        assert_eq!(result.reason, "cancelled");
        assert!(result.checked_windows.is_empty());
    }

    #[test]
    fn hold_longer_than_tap_max_stops_immediately_on_release() {
        let mut ctrl = HoldController::new(Duration::from_millis(350), Duration::from_millis(300));
        let t0 = Instant::now();
        let mut actions = Vec::new();
        ctrl.on_key(true, t0, false, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::Holding);
        assert_eq!(actions, vec![HoldAction::Start]);

        ctrl.on_key(false, t0 + Duration::from_millis(1500), true, &mut |a| {
            actions.push(a)
        });
        assert_eq!(ctrl.state(), HoldState::Idle);
        assert_eq!(actions, vec![HoldAction::Start, HoldAction::Stop]);
    }

    #[test]
    fn single_short_tap_stops_after_double_tap_window() {
        let mut ctrl = HoldController::new(Duration::from_millis(350), Duration::from_millis(300));
        let t0 = Instant::now();
        let mut actions = Vec::new();
        ctrl.on_key(true, t0, false, &mut |a| actions.push(a));
        let t1 = t0 + Duration::from_millis(80);
        ctrl.on_key(false, t1, true, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::PendingDouble);
        assert_eq!(actions, vec![HoldAction::Start]);
        assert!(ctrl.next_timeout(t1, Duration::from_millis(500)) <= Duration::from_millis(300));

        // Before window expires -> still pending
        ctrl.tick(t1 + Duration::from_millis(200), true, &mut |a| {
            actions.push(a)
        });
        assert_eq!(ctrl.state(), HoldState::PendingDouble);
        assert_eq!(actions, vec![HoldAction::Start]);

        // After window expires -> stops
        ctrl.tick(t1 + Duration::from_millis(320), true, &mut |a| {
            actions.push(a)
        });
        assert_eq!(ctrl.state(), HoldState::Idle);
        assert_eq!(actions, vec![HoldAction::Start, HoldAction::Stop]);
    }

    #[test]
    fn double_tap_locks_hands_free_until_next_press() {
        let mut ctrl = HoldController::new(Duration::from_millis(350), Duration::from_millis(300));
        let t0 = Instant::now();
        let mut actions = Vec::new();
        // Tap 1: down -> up
        ctrl.on_key(true, t0, false, &mut |a| actions.push(a));
        let t1 = t0 + Duration::from_millis(80);
        ctrl.on_key(false, t1, true, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::PendingDouble);

        // Tap 2 within window: down -> locks hands-free; up -> stays recording
        let t2 = t1 + Duration::from_millis(120);
        ctrl.on_key(true, t2, true, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::Locked);
        assert_eq!(actions, vec![HoldAction::Start, HoldAction::Locked]);

        let t3 = t2 + Duration::from_millis(70);
        ctrl.on_key(false, t3, true, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::Locked);

        // Dictating hands-free for 25 seconds
        let t4 = t3 + Duration::from_secs(25);
        ctrl.tick(t4, true, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::Locked);
        assert_eq!(actions, vec![HoldAction::Start, HoldAction::Locked]);

        // Tap 3: down stops immediately; up returns to Idle without starting new recording
        ctrl.on_key(true, t4, true, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::WaitRelease);
        assert_eq!(
            actions,
            vec![HoldAction::Start, HoldAction::Locked, HoldAction::Stop]
        );
        let t5 = t4 + Duration::from_millis(60);
        ctrl.on_key(false, t5, false, &mut |a| actions.push(a));
        assert_eq!(ctrl.state(), HoldState::Idle);

        // Next normal press starts fresh recording immediately
        ctrl.on_key(true, t5 + Duration::from_millis(150), false, &mut |a| {
            actions.push(a)
        });
        assert_eq!(ctrl.state(), HoldState::Holding);
        assert_eq!(
            actions,
            vec![
                HoldAction::Start,
                HoldAction::Locked,
                HoldAction::Stop,
                HoldAction::Start
            ]
        );
    }

    #[test]
    fn external_cancel_during_locked_mode_resets_to_idle() {
        let mut ctrl = HoldController::new(Duration::from_millis(350), Duration::from_millis(300));
        let t0 = Instant::now();
        let mut actions = Vec::new();
        ctrl.on_key(true, t0, false, &mut |a| actions.push(a));
        ctrl.on_key(false, t0 + Duration::from_millis(80), true, &mut |a| {
            actions.push(a)
        });
        ctrl.on_key(true, t0 + Duration::from_millis(180), true, &mut |a| {
            actions.push(a)
        });
        ctrl.on_key(false, t0 + Duration::from_millis(230), true, &mut |a| {
            actions.push(a)
        });
        assert_eq!(ctrl.state(), HoldState::Locked);

        // Recording cancelled externally (recording_active becomes false)
        ctrl.tick(t0 + Duration::from_millis(500), false, &mut |a| {
            actions.push(a)
        });
        assert_eq!(ctrl.state(), HoldState::Idle);
    }

    #[test]
    fn wayland_env_recovers_missing_sockets_and_prefers_valid_systemd_env() {
        let dir = env::temp_dir().join(format!(
            "velo-wayland-env-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let wl_path = dir.join("wayland-7");
        let niri_path = dir.join("niri.wayland-7.123.sock");
        let _wl_sock = UnixListener::bind(&wl_path).unwrap();
        let _niri_sock = UnixListener::bind(&niri_path).unwrap();

        // Fallback to runtime socket scan when env & systemd are empty.
        let env_scanned = resolve_wayland_env(HashMap::new(), &dir, false, HashMap::new);
        assert_eq!(
            env_scanned.get("WAYLAND_DISPLAY").map(String::as_str),
            Some("wayland-7")
        );
        assert_eq!(
            env_scanned.get("NIRI_SOCKET").map(String::as_str),
            Some(niri_path.to_string_lossy().as_ref())
        );

        // Prefer valid systemd user environment over stale WAYLAND_DISPLAY.
        let mut stale = HashMap::new();
        stale.insert("WAYLAND_DISPLAY".into(), "wayland-stale".into());
        let mut sys = HashMap::new();
        sys.insert("WAYLAND_DISPLAY".into(), "wayland-7".into());
        sys.insert("NIRI_SOCKET".into(), niri_path.to_string_lossy().into());
        sys.insert("XDG_CURRENT_DESKTOP".into(), "niri".into());
        let env_sys = resolve_wayland_env(stale, &dir, false, || sys);
        assert_eq!(
            env_sys.get("WAYLAND_DISPLAY").map(String::as_str),
            Some("wayland-7")
        );
        assert_eq!(
            env_sys.get("XDG_CURRENT_DESKTOP").map(String::as_str),
            Some("niri")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
