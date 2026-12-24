use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    env,
    ffi::OsString,
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    net::Ipv6Addr,
    path::{Path, PathBuf},
    str::FromStr,
};

const CONFIG_MAX_BYTES: u64 = 16 * 1024;
const NO_PROXY_MAX_BYTES: usize = 4096;
const HTTPS_PROXY_KEYS: [&str; 4] = ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"];
pub const PROXY_KEYS: [&str; 6] = [
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Endpoint(String);

impl Endpoint {
    pub const MAX_LENGTH: usize = 272;

    pub fn url(&self) -> &str {
        &self.0
    }

    pub fn authority(&self) -> &str {
        &self.0["http://".len()..]
    }

    fn host(&self) -> &str {
        self.authority()
            .rsplit_once(':')
            .expect("validated proxy authority with a port")
            .0
            .trim_matches(['[', ']'])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidEndpoint;

impl fmt::Display for InvalidEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Expected an HTTP proxy in the form http://host:port without credentials")
    }
}

impl std::error::Error for InvalidEndpoint {}

impl FromStr for Endpoint {
    type Err = InvalidEndpoint;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() > Self::MAX_LENGTH {
            return Err(InvalidEndpoint);
        }
        let authority = value.strip_prefix("http://").ok_or(InvalidEndpoint)?;
        let (host, port) = authority.rsplit_once(':').ok_or(InvalidEndpoint)?;
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|number| *number != 0 && port.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(InvalidEndpoint)?;
        let valid_host = if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        {
            ip.parse::<Ipv6Addr>().is_ok()
        } else {
            let name = host.strip_suffix('.').unwrap_or(host);
            name.len() <= 253
                && name.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        };
        if !valid_host {
            return Err(InvalidEndpoint);
        }
        Ok(Self(format!("http://{host}:{port}")))
    }
}

impl TryFrom<String> for Endpoint {
    type Error = InvalidEndpoint;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Endpoint> for String {
    fn from(endpoint: Endpoint) -> Self {
        endpoint.0
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WdeckMode {
    #[default]
    Direct,
    System,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamMode {
    #[default]
    Inherit,
    Direct,
    Wdeck,
    Custom,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Settings(Map<String, Value>);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Selection<Mode> {
    pub mode: Mode,
    pub endpoint: Option<Endpoint>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Route {
    #[default]
    Direct,
    Http {
        endpoint: Endpoint,
        no_proxy: String,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub struct SteamLaunchRoute {
    pub route: Route,
    pub bootstrap_proxy: bool,
}

impl Settings {
    pub fn load() -> io::Result<Self> {
        Self::load_at(&settings_path()?)
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_at(&settings_path()?)
    }

    fn load_at(path: &Path) -> io::Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut data = Vec::new();
        file.take(CONFIG_MAX_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > CONFIG_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Proxy settings are too large",
            ));
        }
        Ok(serde_json::from_slice(&data)?)
    }

    fn save_at(&self, path: &Path) -> io::Result<()> {
        let mut data = serde_json::to_vec_pretty(self)?;
        data.push(b'\n');
        if data.len() as u64 > CONFIG_MAX_BYTES {
            data = serde_json::to_vec(self)?;
        }
        if data.len() as u64 > CONFIG_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Proxy settings are too large",
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&data)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }

    pub fn wdeck(&self) -> io::Result<Selection<WdeckMode>> {
        self.selection("wdeck_mode", "wdeck_endpoint", WdeckMode::Custom)
    }

    pub fn steam(&self) -> io::Result<Selection<SteamMode>> {
        self.selection("steam_mode", "steam_endpoint", SteamMode::Custom)
    }

    fn selection<M: Default + DeserializeOwned + PartialEq>(
        &self,
        mode: &str,
        endpoint: &str,
        custom: M,
    ) -> io::Result<Selection<M>> {
        let selection = Selection {
            mode: self.field(mode)?,
            endpoint: self.field(endpoint)?,
        };
        selection.validate(custom)?;
        Ok(selection)
    }

    fn field<T: Default + DeserializeOwned>(&self, name: &str) -> io::Result<T> {
        self.0.get(name).cloned().map_or(Ok(T::default()), |value| {
            serde_json::from_value(value)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid proxy settings"))
        })
    }

    pub fn set_wdeck(&mut self, selection: Selection<WdeckMode>) -> io::Result<()> {
        selection.validate(WdeckMode::Custom)?;
        self.0.insert("wdeck_mode".into(), json!(selection.mode));
        self.0
            .insert("wdeck_endpoint".into(), json!(selection.endpoint));
        Ok(())
    }

    pub fn set_steam(&mut self, selection: Selection<SteamMode>) -> io::Result<()> {
        selection.validate(SteamMode::Custom)?;
        self.0.insert("steam_mode".into(), json!(selection.mode));
        self.0
            .insert("steam_endpoint".into(), json!(selection.endpoint));
        Ok(())
    }

    pub fn wdeck_route(&self, system: &SystemProxy) -> io::Result<Route> {
        self.wdeck()?.wdeck_route(system)
    }

    /// None leaves Steam's inherited environment untouched.
    pub fn steam_route(&self, system: &SystemProxy) -> io::Result<Option<SteamLaunchRoute>> {
        let steam = self.steam()?;
        let (route, bootstrap_proxy) = match steam.mode {
            SteamMode::Inherit => return Ok(None),
            SteamMode::Direct => (Route::Direct, false),
            SteamMode::Wdeck => {
                let wdeck = self.wdeck()?;
                let bootstrap_proxy = wdeck.mode == WdeckMode::Custom;
                (wdeck.wdeck_route(system)?, bootstrap_proxy)
            }
            SteamMode::Custom => (
                custom_route(steam.endpoint.ok_or_else(missing_endpoint)?),
                true,
            ),
        };
        Ok(Some(SteamLaunchRoute {
            route,
            bootstrap_proxy,
        }))
    }
}

impl<M: PartialEq> Selection<M> {
    fn validate(&self, custom: M) -> io::Result<()> {
        if self.mode == custom && self.endpoint.is_none() {
            return Err(missing_endpoint());
        }
        Ok(())
    }
}

impl Selection<WdeckMode> {
    fn wdeck_route(self, system: &SystemProxy) -> io::Result<Route> {
        match self.mode {
            WdeckMode::Direct => Ok(Route::Direct),
            WdeckMode::System => match system.endpoint()? {
                Some(endpoint) => system.route(endpoint),
                None => Ok(Route::Direct),
            },
            WdeckMode::Custom => self.endpoint.map(custom_route).ok_or_else(missing_endpoint),
        }
    }
}

fn custom_route(endpoint: Endpoint) -> Route {
    let mut bypass = vec!["localhost", "127.0.0.1", "::1"];
    let host = endpoint.host();
    if !bypass.iter().any(|entry| host.eq_ignore_ascii_case(entry)) {
        bypass.push(host);
    }
    let no_proxy = bypass.join(",");
    Route::Http { endpoint, no_proxy }
}

fn missing_endpoint() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Custom proxy address is missing",
    )
}

fn settings_path() -> io::Result<PathBuf> {
    config_path(
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        env::home_dir(),
    )
}

fn config_path(xdg: Option<PathBuf>, home: Option<PathBuf>) -> io::Result<PathBuf> {
    xdg.filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .map(|path| path.join("wdeck/proxy.json"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "User config directory unavailable"))
}

pub struct SystemProxy {
    endpoint: Result<Option<Endpoint>, InvalidEndpoint>,
    no_proxy: Option<OsString>,
}

impl SystemProxy {
    pub fn current() -> Self {
        Self::read(|key| env::var_os(key))
    }

    fn read(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let value = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| var(key).filter(|value| !value.is_empty()))
        };
        let endpoint = value(&HTTPS_PROXY_KEYS)
            .map(|value| value.to_str().ok_or(InvalidEndpoint).and_then(str::parse))
            .transpose();
        let no_proxy = value(&["no_proxy", "NO_PROXY"]);
        Self { endpoint, no_proxy }
    }

    pub fn endpoint(&self) -> Result<Option<&Endpoint>, InvalidEndpoint> {
        self.endpoint
            .as_ref()
            .map(Option::as_ref)
            .map_err(|error| *error)
    }

    pub fn bypasses_all(&self) -> bool {
        self.no_proxy
            .as_deref()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|value| value.trim() == "*")
    }

    fn route(&self, endpoint: &Endpoint) -> io::Result<Route> {
        let bypass = match self.no_proxy.as_deref() {
            Some(value) => value
                .to_str()
                .filter(|value| value.len() <= NO_PROXY_MAX_BYTES)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "Invalid proxy bypass list")
                })?,
            None => "",
        };
        Ok(Route::Http {
            endpoint: endpoint.clone(),
            no_proxy: if self.bypasses_all() {
                "*".into()
            } else {
                bypass.into()
            },
        })
    }
}

impl From<InvalidEndpoint> for io::Error {
    fn from(error: InvalidEndpoint) -> Self {
        Self::new(io::ErrorKind::InvalidData, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system(values: &[(&str, &str)]) -> SystemProxy {
        SystemProxy::read(|key| {
            values
                .iter()
                .find_map(|(name, value)| (*name == key).then(|| OsString::from(*value)))
        })
    }

    fn selection<M>(mode: M, url: Option<&str>) -> Selection<M> {
        Selection {
            mode,
            endpoint: url.map(|url| url.parse().unwrap()),
        }
    }

    fn route(url: &str, no_proxy: &str) -> Route {
        Route::Http {
            endpoint: url.parse().unwrap(),
            no_proxy: no_proxy.into(),
        }
    }

    #[test]
    fn endpoint_requires_an_unambiguous_http_authority_and_explicit_port() {
        for value in [
            "http://127.0.0.1:7890",
            "http://proxy.example:3128",
            "http://localhost:80",
            "http://[::1]:8080",
        ] {
            let endpoint: Endpoint = value.parse().unwrap();
            assert_eq!(endpoint.url(), value);
            assert_eq!(endpoint.authority(), &value[7..]);
        }
        for value in [
            "http://proxy.example",
            "http://proxy.example:0",
            "http://proxy.example:65536",
            "http://proxy.example:+10",
            "http://proxy.example:80/",
            "http://proxy.example:80?path",
            "http://proxy.example:80#fragment",
            "http://user:password@proxy.example:80",
            "http://user%40proxy.example:80",
            "http://-option:80",
            "http://proxy.example;cmd:80",
            "http://proxy.example:80\n--proxy",
            "http://proxy.example\t:80",
            "http://proxy.example\\path:80",
            "http://::1:80",
            "http://[invalid]:80",
            "https://proxy.example:80",
            "socks5://proxy.example:80",
        ] {
            assert!(value.parse::<Endpoint>().is_err(), "{value:?}");
            let json = serde_json::to_string(value).unwrap();
            assert!(serde_json::from_str::<Endpoint>(&json).is_err());
        }
    }

    #[test]
    fn mode_resolution_keeps_the_two_consumers_independent() {
        let system = system(&[
            ("https_proxy", "http://system.example:80"),
            ("HTTPS_PROXY", "http://ignored.example:80"),
            ("no_proxy", " .example.org,localhost,::1 "),
        ]);
        let mut settings = Settings::default();
        assert_eq!(settings.wdeck_route(&system).unwrap(), Route::Direct);
        assert_eq!(settings.steam_route(&system).unwrap(), None);
        settings
            .set_wdeck(selection(WdeckMode::System, None))
            .unwrap();
        settings
            .set_steam(selection(
                SteamMode::Custom,
                Some("http://steam.example:3128"),
            ))
            .unwrap();
        let from_system = route("http://system.example:80", " .example.org,localhost,::1 ");
        assert_eq!(settings.wdeck_route(&system).unwrap(), from_system);
        assert_eq!(
            settings.steam_route(&system).unwrap(),
            Some(SteamLaunchRoute {
                route: route(
                    "http://steam.example:3128",
                    "localhost,127.0.0.1,::1,steam.example"
                ),
                bootstrap_proxy: true,
            }),
        );
        settings
            .set_steam(selection(SteamMode::Wdeck, None))
            .unwrap();
        assert_eq!(
            settings.steam_route(&system).unwrap(),
            Some(SteamLaunchRoute {
                route: from_system,
                bootstrap_proxy: false
            }),
        );
        settings
            .set_wdeck(selection(
                WdeckMode::Custom,
                Some("http://wdeck.example:7890"),
            ))
            .unwrap();
        let custom = route(
            "http://wdeck.example:7890",
            "localhost,127.0.0.1,::1,wdeck.example",
        );
        assert_eq!(
            settings.steam_route(&system).unwrap(),
            Some(SteamLaunchRoute {
                route: custom.clone(),
                bootstrap_proxy: true
            }),
        );
        settings
            .set_steam(selection(SteamMode::Direct, None))
            .unwrap();
        assert_eq!(
            settings.steam_route(&system).unwrap(),
            Some(SteamLaunchRoute {
                route: Route::Direct,
                bootstrap_proxy: false
            }),
        );
        assert_eq!(settings.wdeck_route(&system).unwrap(), custom);
    }

    #[test]
    fn system_uses_https_then_generic_proxy_and_rejects_unusable_values() {
        let mut settings = Settings::default();
        settings
            .set_wdeck(selection(WdeckMode::System, None))
            .unwrap();
        assert_eq!(settings.wdeck_route(&system(&[])).unwrap(), Route::Direct);
        let env = system(&[
            ("https_proxy", ""),
            ("ALL_PROXY", "http://proxy.example:80"),
            ("NO_PROXY", "*"),
        ]);
        let Route::Http { endpoint, no_proxy } = settings.wdeck_route(&env).unwrap() else {
            panic!("expected proxy from ALL_PROXY")
        };
        assert_eq!(endpoint.url(), "http://proxy.example:80");
        assert_eq!(no_proxy, "*");
        assert!(env.bypasses_all());
        let invalid = system(&[("https_proxy", "http://user:secret@proxy.example:80")]);
        assert!(settings.wdeck_route(&invalid).is_err());
        assert_eq!(settings.steam_route(&invalid).unwrap(), None);
    }

    #[test]
    fn custom_routes_ignore_an_inherited_wildcard_and_only_bypass_local_hosts_and_the_proxy() {
        let env = system(&[("NO_PROXY", "*")]);
        let mut settings = Settings::default();
        settings
            .set_wdeck(selection(WdeckMode::Custom, Some("http://[::1]:7890")))
            .unwrap();
        settings
            .set_steam(selection(
                SteamMode::Custom,
                Some("http://[2001:db8::1]:7890"),
            ))
            .unwrap();
        assert_eq!(
            settings.wdeck_route(&env).unwrap(),
            route("http://[::1]:7890", "localhost,127.0.0.1,::1")
        );
        let steam = settings.steam_route(&env).unwrap().unwrap();
        assert!(steam.bootstrap_proxy);
        assert_eq!(
            steam.route,
            route(
                "http://[2001:db8::1]:7890",
                "localhost,127.0.0.1,::1,2001:db8::1"
            )
        );
        settings
            .set_steam(selection(SteamMode::Wdeck, None))
            .unwrap();
        assert_eq!(
            settings.steam_route(&env).unwrap().unwrap().route,
            settings.wdeck_route(&env).unwrap()
        );
    }

    #[test]
    fn settings_are_saved_atomically_in_the_xdg_user_config_directory() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let path = config_path(Some(directory.path().join("xdg")), Some(home.clone())).unwrap();
        assert_eq!(path, directory.path().join("xdg/wdeck/proxy.json"));
        assert_eq!(
            config_path(Some(PathBuf::from("relative")), Some(home.clone())).unwrap(),
            home.join(".config/wdeck/proxy.json"),
        );
        assert_eq!(Settings::load_at(&path).unwrap(), Settings::default());
        let mut settings = Settings::default();
        settings
            .set_wdeck(selection(WdeckMode::Custom, Some("http://localhost:7890")))
            .unwrap();
        settings
            .set_steam(selection(SteamMode::Wdeck, Some("http://proxy.example:80")))
            .unwrap();
        settings.save_at(&path).unwrap();
        assert_eq!(Settings::load_at(&path).unwrap(), settings);
        settings
            .set_steam(selection(
                SteamMode::Direct,
                Some("http://proxy.example:80"),
            ))
            .unwrap();
        settings.save_at(&path).unwrap();
        assert_eq!(Settings::load_at(&path).unwrap(), settings);
        assert_eq!(path.parent().unwrap().read_dir().unwrap().count(), 1);
        let mut invalid = settings.clone();
        assert!(invalid
            .set_wdeck(selection(WdeckMode::Custom, None))
            .is_err());
        assert_eq!(invalid, settings);
        assert_eq!(Settings::load_at(&path).unwrap(), settings);
        fs::write(&path, b"{").unwrap();
        assert!(Settings::load_at(&path).is_err());
    }

    #[test]
    fn invalid_settings_are_isolated_unless_steam_follows_wdeck() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("proxy.json");
        let env = system(&[]);
        fs::write(
            &path,
            br#"{"wdeck_mode":"custom","wdeck_endpoint":"http://user@host:80","steam_mode":"direct"}"#,
        ).unwrap();
        let mut settings = Settings::load_at(&path).unwrap();
        assert!(settings.wdeck_route(&env).is_err());
        assert_eq!(
            settings.steam_route(&env).unwrap().unwrap().route,
            Route::Direct
        );
        settings
            .set_steam(selection(SteamMode::Wdeck, None))
            .unwrap();
        assert!(settings.steam_route(&env).is_err());
        settings.save_at(&path).unwrap();
        let mut settings = Settings::load_at(&path).unwrap();
        assert!(settings.wdeck().is_err());
        assert_eq!(settings.steam().unwrap().mode, SteamMode::Wdeck);
        settings.set_wdeck(Selection::default()).unwrap();
        assert_eq!(
            settings.steam_route(&env).unwrap().unwrap().route,
            Route::Direct
        );

        fs::write(&path, br#"{"steam_mode":14,"wdeck_mode":"system"}"#).unwrap();
        let mut settings = Settings::load_at(&path).unwrap();
        assert!(settings.steam_route(&env).is_err());
        assert_eq!(settings.wdeck_route(&env).unwrap(), Route::Direct);
        settings
            .set_wdeck(selection(WdeckMode::Custom, Some("http://localhost:7890")))
            .unwrap();
        settings.save_at(&path).unwrap();
        let mut settings = Settings::load_at(&path).unwrap();
        assert!(settings.steam().is_err());
        assert_eq!(settings.wdeck().unwrap().mode, WdeckMode::Custom);
        settings.set_steam(Selection::default()).unwrap();
        assert_eq!(settings.steam_route(&env).unwrap(), None);
        assert_eq!(settings.wdeck().unwrap().mode, WdeckMode::Custom);
    }
}
