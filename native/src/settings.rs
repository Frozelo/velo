use anyhow::{Context, Result, bail};
use serde_json::json;
use std::{
    env,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Provider {
    #[default]
    Auto,
    Local,
    OpenRouter,
    PlusVibe,
}

impl Provider {
    pub const ALL: [Self; 4] = [Self::Auto, Self::Local, Self::OpenRouter, Self::PlusVibe];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Local => "local",
            Self::OpenRouter => "openrouter",
            Self::PlusVibe => "plusvibe",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "local" => Ok(Self::Local),
            "openrouter" => Ok(Self::OpenRouter),
            "plusvibe" => Ok(Self::PlusVibe),
            _ => bail!("Допустимые режимы провайдера: auto, local, openrouter, plusvibe"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Auto => {
                "Сначала локальный GigaAM (если запущен), затем OpenRouter и резервный PlusVibe."
            }
            Self::Local => {
                "Только локальный STT-сервер (GigaAM v3). Аудио не отправляется в облако."
            }
            Self::OpenRouter => {
                "Распознавание только через OpenRouter. Автоматического перехода на PlusVibe нет."
            }
            Self::PlusVibe => {
                "Распознавание только через PlusVibe. Удобно, когда OpenRouter недоступен без VPN."
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PolishMode {
    #[default]
    Off,
    Auto,
    Always,
}

impl PolishMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Auto, Self::Always];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Always => "always",
        }
    }

    pub fn parse_env(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "never" => Ok(Self::Off),
            "auto" | "hybrid" => Ok(Self::Auto),
            "1" | "always" | "true" => Ok(Self::Always),
            _ => bail!("VELO_POLISH должен быть 0, 1, off, auto или always"),
        }
    }

    fn parse_json(value: &serde_json::Value) -> Result<Self> {
        if let Some(flag) = value.as_bool() {
            return Ok(if flag { Self::Always } else { Self::Off });
        }
        if let Some(s) = value.as_str() {
            return match s {
                "off" => Ok(Self::Off),
                "auto" => Ok(Self::Auto),
                "always" => Ok(Self::Always),
                _ => bail!("Параметр polish должен быть off, auto, always или true/false"),
            };
        }
        bail!("Параметр polish должен быть off, auto, always или true/false")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CapsulePosition {
    TopLeft,
    TopCenter,
    TopRight,
    LeftCenter,
    RightCenter,
    BottomLeft,
    #[default]
    BottomCenter,
    BottomRight,
}

impl CapsulePosition {
    #[allow(dead_code)]
    pub const ALL: [Self; 8] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::LeftCenter,
        Self::RightCenter,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopCenter => "top-center",
            Self::TopRight => "top-right",
            Self::LeftCenter => "left-center",
            Self::RightCenter => "right-center",
            Self::BottomLeft => "bottom-left",
            Self::BottomCenter => "bottom-center",
            Self::BottomRight => "bottom-right",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "top-left" => Ok(Self::TopLeft),
            "top-center" | "top" => Ok(Self::TopCenter),
            "top-right" => Ok(Self::TopRight),
            "left-center" | "left" => Ok(Self::LeftCenter),
            "right-center" | "right" => Ok(Self::RightCenter),
            "bottom-left" => Ok(Self::BottomLeft),
            "bottom-center" | "bottom" => Ok(Self::BottomCenter),
            "bottom-right" => Ok(Self::BottomRight),
            _ => bail!(
                "Допустимые позиции капсулы: top-left, top-center, top-right, left-center, right-center, bottom-left, bottom-center, bottom-right"
            ),
        }
    }

    pub fn grid_coords(self) -> (i32, i32) {
        match self {
            Self::TopLeft => (0, 0),
            Self::TopCenter => (1, 0),
            Self::TopRight => (2, 0),
            Self::LeftCenter => (0, 1),
            Self::RightCenter => (2, 1),
            Self::BottomLeft => (0, 2),
            Self::BottomCenter => (1, 2),
            Self::BottomRight => (2, 2),
        }
    }

    pub fn from_grid_coords(col: i32, row: i32) -> Option<Self> {
        match (col, row) {
            (0, 0) => Some(Self::TopLeft),
            (1, 0) => Some(Self::TopCenter),
            (2, 0) => Some(Self::TopRight),
            (0, 1) => Some(Self::LeftCenter),
            (2, 1) => Some(Self::RightCenter),
            (0, 2) => Some(Self::BottomLeft),
            (1, 2) => Some(Self::BottomCenter),
            (2, 2) => Some(Self::BottomRight),
            _ => None,
        }
    }

    /// Move one step along the screen perimeter in the given drag direction `(dx, dy)`.
    pub fn step_in_direction(self, dx: f64, dy: f64) -> Self {
        let step_x = if dx > 0.0 {
            1
        } else if dx < 0.0 {
            -1
        } else {
            0
        };
        let step_y = if dy > 0.0 {
            1
        } else if dy < 0.0 {
            -1
        } else {
            0
        };
        // Ignore minor off-axis drift unless genuinely diagonal.
        let (sx, sy) = if dx.abs() > dy.abs() * 2.0 {
            (step_x, 0)
        } else if dy.abs() > dx.abs() * 2.0 {
            (0, step_y)
        } else {
            (step_x, step_y)
        };
        let (col, row) = self.grid_coords();
        let mut next_col = (col + sx).clamp(0, 2);
        let mut next_row = (row + sy).clamp(0, 2);
        // Never land in the center (1, 1): jump across to the opposite edge instead.
        if next_col == 1 && next_row == 1 {
            next_col = (next_col + sx).clamp(0, 2);
            next_row = (next_row + sy).clamp(0, 2);
        }
        Self::from_grid_coords(next_col, next_row).unwrap_or(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub provider: Provider,
    pub polish: PolishMode,
    pub capsule_position: CapsulePosition,
    pub tap_max_ms: u64,
    pub double_tap_ms: u64,
    pub idle_unload_seconds: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            polish: PolishMode::default(),
            capsule_position: CapsulePosition::default(),
            tap_max_ms: 350,
            double_tap_ms: 300,
            idle_unload_seconds: 300,
        }
    }
}

pub fn path() -> Result<PathBuf> {
    let root = match env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").context("HOME is required")?).join(".config"),
    };
    Ok(root.join("velo-native/settings.json"))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).context("Не удалось открыть настройки Velo"),
        };
        if !file.metadata()?.is_file() {
            bail!("Настройки Velo должны быть обычным файлом");
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            bail!("Файл настроек Velo превышает 16 КиБ");
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).context("Некорректный JSON в настройках Velo")?;
        let object = value
            .as_object()
            .context("Настройки Velo должны содержать объект JSON")?;
        if object.get("version").and_then(|v| v.as_u64()) != Some(1) {
            bail!("Неподдерживаемая версия настроек Velo");
        }
        if object.keys().any(|key| {
            ![
                "version",
                "provider",
                "polish",
                "capsule_position",
                "tap_max_ms",
                "double_tap_ms",
                "idle_unload_seconds",
            ]
            .contains(&key.as_str())
        }) {
            bail!("В настройках Velo есть неизвестные поля; файл оставлен без изменений");
        }
        let defaults = Self::default();
        let provider = Provider::parse(
            object
                .get("provider")
                .and_then(|v| v.as_str())
                .context("В настройках Velo не указан провайдер")?,
        )?;
        let polish = match object.get("polish") {
            None => PolishMode::Off,
            Some(value) => PolishMode::parse_json(value)?,
        };
        let capsule_position = match object.get("capsule_position") {
            None => defaults.capsule_position,
            Some(value) => CapsulePosition::parse(
                value
                    .as_str()
                    .context("Параметр capsule_position должен быть строкой")?,
            )?,
        };
        let tap_max_ms = match object.get("tap_max_ms") {
            None => defaults.tap_max_ms,
            Some(value) => value
                .as_u64()
                .filter(|&v| (100..=1500).contains(&v))
                .context("Параметр tap_max_ms должен быть числом от 100 до 1500")?,
        };
        let double_tap_ms = match object.get("double_tap_ms") {
            None => defaults.double_tap_ms,
            Some(value) => value
                .as_u64()
                .filter(|&v| v <= 1500)
                .context("Параметр double_tap_ms должен быть числом от 0 до 1500")?,
        };
        let idle_unload_seconds = match object.get("idle_unload_seconds") {
            None => defaults.idle_unload_seconds,
            Some(value) => value
                .as_u64()
                .filter(|&v| v <= 86_400)
                .context("Параметр idle_unload_seconds должен быть числом от 0 до 86400")?,
        };
        Ok(Self {
            provider,
            polish,
            capsule_position,
            tap_max_ms,
            double_tap_ms,
            idle_unload_seconds,
        })
    }

    pub fn save(self, path: &Path) -> Result<()> {
        let directory = path.parent().context("Settings directory")?;
        fs::create_dir_all(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        crate::sessions::atomic_json(
            path,
            &json!({
                "version": 1,
                "provider": self.provider.as_str(),
                "polish": self.polish.as_str(),
                "capsule_position": self.capsule_position.as_str(),
                "tap_max_ms": self.tap_max_ms,
                "double_tap_ms": self.double_tap_ms,
                "idle_unload_seconds": self.idle_unload_seconds,
            }),
            false,
        )
    }
}

pub fn environment_override() -> Result<Option<String>> {
    environment_value("VELO_PROVIDER")
}

pub fn environment_value(variable: &str) -> Result<Option<String>> {
    match env::var(variable) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(_) => bail!("{variable} содержит некорректное значение"),
    }
}

pub fn parse_polish(value: &str) -> Result<PolishMode> {
    PolishMode::parse_env(value)
}

pub fn config_at(path: &Path, provider: Option<&str>, polish: Option<&str>) -> Result<Config> {
    let mut config = if provider.is_some() && polish.is_some() {
        Config::default()
    } else {
        Config::load(path)?
    };
    if let Some(value) = provider {
        config.provider = Provider::parse(value).context("Некорректный VELO_PROVIDER")?;
    }
    if let Some(value) = polish {
        config.polish = parse_polish(value)?;
    }
    Ok(config)
}

pub fn save_capsule_position(position: CapsulePosition) -> Result<()> {
    let path = path()?;
    let mut config = Config::load(&path)?;
    if config.capsule_position != position {
        config.capsule_position = position;
        config.save(&path)?;
    }
    Ok(())
}

pub fn effective_capsule_position() -> CapsulePosition {
    if let Ok(edge) = env::var("VELO_CAPSULE_EDGE")
        && let Ok(pos) = CapsulePosition::parse(&edge)
    {
        return pos;
    }
    path()
        .ok()
        .and_then(|p| Config::load(&p).ok())
        .map(|c| c.capsule_position)
        .unwrap_or_default()
}

pub fn effective_config() -> Result<Config> {
    config_at(
        &path()?,
        environment_override()?.as_deref(),
        environment_value("VELO_POLISH")?.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            Self(env::temp_dir().join(format!(
                "velo-settings-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )))
        }
        fn path(&self) -> PathBuf {
            self.0.join("settings.json")
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saved_changes_are_seen_on_next_load_and_environment_takes_priority() {
        let f = Fixture::new();
        assert_eq!(config_at(&f.path(), None, None).unwrap(), Config::default());
        Config {
            provider: Provider::PlusVibe,
            polish: PolishMode::Auto,
            ..Config::default()
        }
        .save(&f.path())
        .unwrap();
        assert_eq!(
            config_at(&f.path(), None, None).unwrap(),
            Config {
                provider: Provider::PlusVibe,
                polish: PolishMode::Auto,
                ..Config::default()
            }
        );
        assert_eq!(
            config_at(&f.path(), Some("local"), Some("1")).unwrap(),
            Config {
                provider: Provider::Local,
                polish: PolishMode::Always,
                ..Config::default()
            }
        );
        assert_eq!(
            config_at(&f.path(), Some("openrouter"), Some("0")).unwrap(),
            Config {
                provider: Provider::OpenRouter,
                polish: PolishMode::Off,
                ..Config::default()
            }
        );
        assert!(config_at(&f.path(), Some("typo"), None).is_err());
        assert!(config_at(&f.path(), None, Some("yes")).is_err());
        Config::default()
        .save(&f.path())
        .unwrap();
        assert_eq!(config_at(&f.path(), None, None).unwrap(), Config::default());
        assert_eq!(
            fs::metadata(&f.0).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(f.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }

    #[test]
    fn legacy_bool_polish_and_invalid_files_are_handled_correctly() {
        let f = Fixture::new();
        fs::create_dir(&f.0).unwrap();
        // Legacy provider-only file -> PolishMode::Off
        fs::write(f.path(), br#"{"version":1,"provider":"plusvibe"}"#).unwrap();
        assert_eq!(Config::load(&f.path()).unwrap().polish, PolishMode::Off);
        // Legacy boolean true/false -> Always / Off
        fs::write(
            f.path(),
            br#"{"version":1,"provider":"auto","polish":true}"#,
        )
        .unwrap();
        assert_eq!(Config::load(&f.path()).unwrap().polish, PolishMode::Always);
        fs::write(
            f.path(),
            br#"{"version":1,"provider":"local","polish":false}"#,
        )
        .unwrap();
        assert_eq!(
            Config::load(&f.path()).unwrap(),
            Config {
                provider: Provider::Local,
                polish: PolishMode::Off,
                ..Config::default()
            }
        );
        for bytes in [
            b"{partial".as_slice(),
            br#"{"version":2,"provider":"auto"}"#,
            br#"{"version":1,"provider":"typo"}"#,
            br#"{"version":1,"provider":"auto","polish":"maybe"}"#,
            br#"{"version":1,"provider":"auto","capsule_position":"middle"}"#,
            br#"{"version":1,"provider":"auto","api_key":"do-not-store"}"#,
        ] {
            fs::write(f.path(), bytes).unwrap();
            assert!(config_at(&f.path(), None, None).is_err());
            assert_eq!(fs::read(f.path()).unwrap(), bytes);
            assert_eq!(
                config_at(&f.path(), Some("plusvibe"), Some("auto"))
                    .unwrap(),
                Config {
                    provider: Provider::PlusVibe,
                    polish: PolishMode::Auto,
                    ..Config::default()
                }
            );
        }
        fs::write(f.path(), vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert!(Config::load(&f.path()).is_err());
        fs::remove_file(f.path()).unwrap();
        std::os::unix::fs::symlink("missing", f.path()).unwrap();
        assert!(Config::load(&f.path()).is_err());
    }

    #[test]
    fn capsule_position_steps_cleanly_around_screen_perimeter() {
        assert_eq!(
            CapsulePosition::BottomCenter.step_in_direction(-50.0, 0.0),
            CapsulePosition::BottomLeft
        );
        assert_eq!(
            CapsulePosition::BottomCenter.step_in_direction(50.0, 0.0),
            CapsulePosition::BottomRight
        );
        assert_eq!(
            CapsulePosition::BottomCenter.step_in_direction(0.0, -50.0),
            CapsulePosition::TopCenter
        );
        assert_eq!(
            CapsulePosition::BottomLeft.step_in_direction(0.0, -50.0),
            CapsulePosition::LeftCenter
        );
        assert_eq!(
            CapsulePosition::LeftCenter.step_in_direction(50.0, 0.0),
            CapsulePosition::RightCenter
        );
        assert_eq!(
            CapsulePosition::LeftCenter.step_in_direction(0.0, -50.0),
            CapsulePosition::TopLeft
        );
        for pos in CapsulePosition::ALL {
            assert_eq!(CapsulePosition::parse(pos.as_str()).unwrap(), pos);
        }
    }
}
