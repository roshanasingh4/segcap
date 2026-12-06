//! Which proxy a request goes through.
//!
//! Editing suites sit in offices whose networks only let traffic out
//! through a proxy. The uploader honours the proxy the machine is set up
//! with, in this order:
//!
//! 1. The environment: `HTTPS_PROXY` for `https://` servers, `HTTP_PROXY`
//!    for `http://` ones, `ALL_PROXY` for both, and `NO_PROXY` for the
//!    hosts that go direct. Lower-case names win over upper-case ones.
//!    When any of the three proxy variables is set, the Windows settings
//!    are not looked at: the environment is the more specific choice.
//! 2. Windows' automatic configuration: a setup script (PAC) or
//!    "detect settings automatically" (WPAD). The uploader cannot run a
//!    PAC script itself; on Windows it asks WinHTTP, which can, once per
//!    host and again every few minutes ([`AUTO_TTL`]). The engine hands
//!    that in as an [`AutoProxy`]. Where there is none (other platforms),
//!    a PAC setting is reported as not supported.
//! 3. Windows' manual proxy ("Use a proxy server"), with its exception
//!    list, as the Internet Options or Settings page stores them.
//! 4. No proxy.
//!
//! What works through a proxy: `http://` proxies (HTTPS requests are
//! tunnelled with `CONNECT`) and `https://` proxies, with no sign-in or
//! with a user and password in the proxy URL (basic). What does not:
//! SOCKS proxies (ignored, and said so), and proxies that want NTLM or
//! Kerberos sign-in (the proxy answers 407; see
//! [`crate::client::ApiError::explain`]).
//!
//! Requests to this machine itself (`localhost`, `127.0.0.0/8`, `::1`)
//! never go through a proxy.
//!
//! A proxy that inspects HTTPS presents its own certificate. That works
//! when its root certificate is in the Windows certificate store, which
//! is what the TLS verification uses; otherwise the connection fails and
//! the error says so.

use reqwest::Url;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// How long an answer from automatic configuration is used for a host
/// before it is asked for again.
pub const AUTO_TTL: Duration = Duration::from_secs(300);

/// The proxy settings of the signed-in Windows user, as strings in the
/// form Windows stores them. All empty on other platforms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemProxy {
    /// "Use a proxy server": `host:port`, or per protocol
    /// `http=host:port;https=host:port`.
    pub proxy: Option<String>,
    /// The exceptions: `*.example.com;10.*;<local>`.
    pub bypass: Option<String>,
    /// "Use setup script": the URL of a PAC file.
    pub pac_url: Option<String>,
    /// "Automatically detect settings" (WPAD).
    pub auto_detect: bool,
}

impl SystemProxy {
    fn automatic(&self) -> bool {
        self.auto_detect || self.pac_url.is_some()
    }
}

/// Asks the system which proxy automatic configuration gives for a URL.
/// The answer is a proxy list as WinHTTP returns it (`host:port`, several
/// separated by `;`), or `None` for a direct connection or when the
/// system could not tell.
pub type AutoProxy = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Something in the settings that is not supported and was left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsupported {
    /// A SOCKS proxy, with where it was configured.
    Socks(&'static str),
    /// A setup script or automatic detection, and nothing here to
    /// evaluate it.
    AutoConfig,
    /// A proxy setting that could not be read as a URL.
    Unreadable(&'static str),
}

impl Unsupported {
    /// A sentence for the user.
    pub fn message(&self) -> String {
        match self {
            Self::Socks(place) => format!(
                "The SOCKS proxy in {place} is not supported and is not used. Set HTTPS_PROXY to an HTTP proxy instead."
            ),
            Self::AutoConfig => "Windows is set to configure the proxy automatically (setup script or automatic detection), which cannot be used here. Set HTTPS_PROXY to the proxy's address instead.".into(),
            Self::Unreadable(place) => format!(
                "The proxy in {place} could not be understood and is not used. Use the form http://host:port."
            ),
        }
    }
}

/// Where the proxy for a request comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Environment,
    AutoConfig,
    SystemSettings,
    Direct,
}

/// The proxies taken from the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EnvProxy {
    https: Option<Url>,
    http: Option<Url>,
    no_proxy: Vec<String>,
    /// Any of the proxy variables was set (even to something unusable).
    present: bool,
}

/// A parsed proxy plan: see the module documentation for the order.
pub struct ProxyPlan {
    env: EnvProxy,
    system: SystemProxy,
    system_https: Option<Url>,
    system_http: Option<Url>,
    bypass: Vec<String>,
    auto: Option<AutoProxy>,
    auto_cache: Mutex<HashMap<String, (Instant, Option<Url>)>>,
    unsupported: Vec<Unsupported>,
}

impl std::fmt::Debug for ProxyPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Proxy URLs can carry a password: only the summary is printed.
        f.debug_struct("ProxyPlan")
            .field("summary", &self.summary())
            .finish_non_exhaustive()
    }
}

/// Reads one proxy address. Without a scheme it is an HTTP proxy.
fn parse_proxy(raw: &str, place: &'static str) -> Result<Url, Unsupported> {
    let raw = raw.trim();
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let url = Url::parse(&with_scheme).map_err(|_| Unsupported::Unreadable(place))?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Ok(url),
        s if s.starts_with("socks") => Err(Unsupported::Socks(place)),
        _ => Err(Unsupported::Unreadable(place)),
    }
}

/// The proxy for `scheme` from a Windows proxy string: one address for
/// everything (`proxy:8080`), or one per protocol
/// (`http=a:80;https=b:443`). With per-protocol entries, a protocol
/// that is not listed goes direct, as it does in Windows.
fn windows_proxy_for(
    list: &str,
    scheme: &str,
    place: &'static str,
    unsupported: &mut Vec<Unsupported>,
) -> Option<Url> {
    let mut general = None;
    for token in list.split([';', ' ', '\t', '\n']).filter(|t| !t.is_empty()) {
        let (protocol, address) = match token.split_once('=') {
            Some((p, a)) => (Some(p.trim().to_ascii_lowercase()), a),
            None => (None, token),
        };
        match protocol.as_deref() {
            Some("socks") => {
                let note = Unsupported::Socks(place);
                if !unsupported.contains(&note) {
                    unsupported.push(note);
                }
            }
            Some(p) if p != scheme => {}
            tagged => match parse_proxy(address, place) {
                Ok(url) if tagged.is_some() => return Some(url),
                Ok(url) => general = general.or(Some(url)),
                Err(note) => {
                    if !unsupported.contains(&note) {
                        unsupported.push(note);
                    }
                }
            },
        }
    }
    general
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `NO_PROXY` matching: `*` is everything; otherwise an entry matches
/// the host itself and its subdomains (a leading dot or `*.` is
/// allowed), optionally only on one port (`host:port`). IP ranges in
/// CIDR form are not supported.
fn no_proxy_matches(entries: &[String], host: &str, port: Option<u16>) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    entries.iter().any(|entry| {
        if entry == "*" {
            return true;
        }
        let (name, entry_port) = match entry.rsplit_once(':') {
            // Not an IPv6 literal, and the part after the colon is a port.
            Some((name, p)) if !name.contains(':') && p.parse::<u16>().is_ok() => {
                (name, p.parse::<u16>().ok())
            }
            _ => (entry.as_str(), None),
        };
        if entry_port.is_some() && entry_port != port {
            return false;
        }
        let name = name
            .trim_start_matches("*.")
            .trim_start_matches('.')
            .trim_start_matches('[')
            .trim_end_matches(']');
        !name.is_empty() && (host == name || host.ends_with(&format!(".{name}")))
    })
}

/// A Windows exception: `<local>` is every name without a dot, anything
/// else is a pattern in which `*` stands for any run of characters.
fn bypass_matches(patterns: &[String], host: &str) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    patterns.iter().any(|pattern| {
        if pattern == "<local>" {
            return !host.contains('.') && !host.contains(':');
        }
        // An exception may carry a scheme; the host is what counts here.
        let pattern = pattern.rsplit("://").next().unwrap_or(pattern);
        glob(pattern, &host)
    })
}

/// `*` wildcard match, both sides lower-case ASCII.
fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut segments: Vec<&str> = parts.collect();
    if segments.is_empty() {
        return rest.is_empty();
    }
    let tail = segments.pop().unwrap_or("");
    for segment in segments {
        match rest.find(segment) {
            Some(at) => rest = &rest[at + segment.len()..],
            None => return false,
        }
    }
    rest.ends_with(tail)
}

impl ProxyPlan {
    /// Builds the plan from the environment (`env` returns a variable's
    /// value), the Windows settings and, if there is one, the system's
    /// resolver for automatic configuration.
    pub fn resolve(
        env: impl Fn(&str) -> Option<String>,
        system: SystemProxy,
        auto: Option<AutoProxy>,
    ) -> Self {
        let mut unsupported = Vec::new();
        // Lower case first, as curl does.
        let var = |lower: &str, upper: &str| {
            env(lower)
                .or_else(|| env(upper))
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mut read = |value: Option<String>, place: &'static str| {
            value.and_then(|raw| match parse_proxy(&raw, place) {
                Ok(url) => Some(url),
                Err(note) => {
                    unsupported.push(note);
                    None
                }
            })
        };
        let https_var = var("https_proxy", "HTTPS_PROXY");
        let http_var = var("http_proxy", "HTTP_PROXY");
        let all_var = var("all_proxy", "ALL_PROXY");
        let present = https_var.is_some() || http_var.is_some() || all_var.is_some();
        let all = read(all_var, "ALL_PROXY");
        let env = EnvProxy {
            https: read(https_var, "HTTPS_PROXY").or_else(|| all.clone()),
            http: read(http_var, "HTTP_PROXY").or(all),
            no_proxy: var("no_proxy", "NO_PROXY")
                .map(|list| {
                    list.split(',')
                        .map(|e| e.trim().to_ascii_lowercase())
                        .filter(|e| !e.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            present,
        };

        let place = "the Windows proxy settings";
        let (mut system_https, mut system_http) = (None, None);
        if let Some(list) = system.proxy.as_deref() {
            system_https = windows_proxy_for(list, "https", place, &mut unsupported);
            system_http = windows_proxy_for(list, "http", place, &mut unsupported);
        }
        let bypass = system
            .bypass
            .as_deref()
            .unwrap_or("")
            .split([';', ' ', '\t', '\n'])
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        if !env.present && system.automatic() && auto.is_none() {
            unsupported.push(Unsupported::AutoConfig);
        }
        Self {
            env,
            system,
            system_https,
            system_http,
            bypass,
            auto,
            auto_cache: Mutex::new(HashMap::new()),
            unsupported,
        }
    }

    /// The Windows settings this plan was made from.
    pub fn system(&self) -> &SystemProxy {
        &self.system
    }

    /// What in the settings is not supported and was left out.
    pub fn unsupported(&self) -> &[Unsupported] {
        &self.unsupported
    }

    /// The proxy for a request to `url`, and where it comes from.
    pub fn route(&self, url: &Url) -> (Option<Url>, Source) {
        let https = url.scheme() == "https";
        let Some(host) = url.host_str() else {
            return (None, Source::Direct);
        };
        if is_loopback(host) {
            return (None, Source::Direct);
        }
        if self.env.present {
            if no_proxy_matches(&self.env.no_proxy, host, url.port_or_known_default()) {
                return (None, Source::Direct);
            }
            let proxy = if https {
                &self.env.https
            } else {
                &self.env.http
            };
            return match proxy {
                Some(p) => (Some(p.clone()), Source::Environment),
                None => (None, Source::Direct),
            };
        }
        if self.system.automatic() {
            if let Some(auto) = &self.auto {
                if let Some(proxy) = self.auto_route(auto, url) {
                    return (Some(proxy), Source::AutoConfig);
                }
                // No answer or "direct": Windows falls back to the
                // manual proxy when there is one.
            }
        }
        let manual = if https {
            &self.system_https
        } else {
            &self.system_http
        };
        match manual {
            Some(p) if !bypass_matches(&self.bypass, host) => {
                (Some(p.clone()), Source::SystemSettings)
            }
            _ => (None, Source::Direct),
        }
    }

    /// The proxy for a request to `url`, if any.
    pub fn proxy_for(&self, url: &Url) -> Option<Url> {
        self.route(url).0
    }

    /// Automatic configuration is asked once per origin and the answer
    /// kept for [`AUTO_TTL`]: asking can mean fetching a script.
    fn auto_route(&self, auto: &AutoProxy, url: &Url) -> Option<Url> {
        let key = format!(
            "{}://{}:{}",
            url.scheme(),
            url.host_str().unwrap_or(""),
            url.port_or_known_default().unwrap_or(0)
        );
        let now = Instant::now();
        if let Some((at, cached)) = self
            .auto_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            if now.duration_since(*at) < AUTO_TTL {
                return cached.clone();
            }
        }
        // Asked without the lock: a slow lookup for one host does not
        // hold up requests to another. The path is left out: a presigned
        // URL is a credential and no script needs it.
        let answer = auto(&format!("{key}/")).and_then(|list| {
            windows_proxy_for(
                &list,
                url.scheme(),
                "automatic configuration",
                &mut Vec::new(),
            )
        });
        self.auto_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (now, answer.clone()));
        answer
    }

    /// One line for a log: where proxies come from, never an address
    /// (it can hold a password).
    pub fn summary(&self) -> &'static str {
        if self.env.present {
            "proxy from the environment (HTTPS_PROXY, HTTP_PROXY, ALL_PROXY, NO_PROXY)"
        } else if self.system.automatic() && self.auto.is_some() {
            "proxy from Windows automatic configuration"
        } else if self.system_https.is_some() || self.system_http.is_some() {
            "proxy from the Windows proxy settings"
        } else {
            "no proxy"
        }
    }
}

static CURRENT: RwLock<Option<Arc<ProxyPlan>>> = RwLock::new(None);
static FROM_ENV: OnceLock<Arc<ProxyPlan>> = OnceLock::new();

/// Sets the plan every HTTP client of this process uses from now on,
/// also the clients that exist already. The app calls this at launch
/// with the Windows settings, and again when they change.
pub fn configure(system: SystemProxy, auto: Option<AutoProxy>) -> Arc<ProxyPlan> {
    install(ProxyPlan::resolve(|k| std::env::var(k).ok(), system, auto))
}

/// Puts `plan` in force as it is. [`configure`] is this with the plan
/// made from the process environment.
pub fn install(plan: ProxyPlan) -> Arc<ProxyPlan> {
    let plan = Arc::new(plan);
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(plan.clone());
    plan
}

/// The plan in force. Until [`configure`] is called it is the
/// environment alone.
pub fn current() -> Arc<ProxyPlan> {
    if let Some(plan) = CURRENT.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return plan.clone();
    }
    FROM_ENV
        .get_or_init(|| {
            Arc::new(ProxyPlan::resolve(
                |k| std::env::var(k).ok(),
                SystemProxy::default(),
                None,
            ))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        }
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn proxy(plan: &ProxyPlan, target: &str) -> Option<String> {
        plan.proxy_for(&url(target)).map(|u| u.to_string())
    }

    #[test]
    fn without_any_setting_everything_goes_direct() {
        let plan = ProxyPlan::resolve(env(&[]), SystemProxy::default(), None);
        assert_eq!(proxy(&plan, "https://segcap.example.com/v1"), None);
        assert_eq!(plan.summary(), "no proxy");
        assert!(plan.unsupported().is_empty());
    }

    #[test]
    fn the_environment_picks_the_proxy_by_scheme() {
        let plan = ProxyPlan::resolve(
            env(&[
                ("HTTPS_PROXY", "http://proxy.corp:8080"),
                ("HTTP_PROXY", "plain.corp:3128"),
            ]),
            SystemProxy::default(),
            None,
        );
        assert_eq!(
            proxy(&plan, "https://segcap.example.com/v1").as_deref(),
            Some("http://proxy.corp:8080/")
        );
        // No scheme means an HTTP proxy.
        assert_eq!(
            proxy(&plan, "http://segcap.example.com/v1").as_deref(),
            Some("http://plain.corp:3128/")
        );
        assert_eq!(
            plan.route(&url("https://s3.example.com/x")).1,
            Source::Environment
        );
    }

    #[test]
    fn lower_case_wins_and_all_proxy_fills_in() {
        let plan = ProxyPlan::resolve(
            env(&[
                ("https_proxy", "http://lower:1"),
                ("HTTPS_PROXY", "http://upper:1"),
                ("ALL_PROXY", "http://all:1"),
            ]),
            SystemProxy::default(),
            None,
        );
        assert_eq!(
            proxy(&plan, "https://a.example/").as_deref(),
            Some("http://lower:1/")
        );
        assert_eq!(
            proxy(&plan, "http://a.example/").as_deref(),
            Some("http://all:1/")
        );
    }

    #[test]
    fn no_proxy_lists_hosts_that_go_direct() {
        let plan = ProxyPlan::resolve(
            env(&[
                ("HTTPS_PROXY", "http://proxy.corp:8080"),
                (
                    "NO_PROXY",
                    "internal.example, .lab.example ,*.dev.example,10.1.2.3,storage.example:9000",
                ),
            ]),
            SystemProxy::default(),
            None,
        );
        for direct in [
            "https://internal.example/",
            "https://a.internal.example/",
            "https://x.lab.example/",
            "https://lab.example/",
            "https://y.dev.example/",
            "https://10.1.2.3/",
            "https://storage.example:9000/bucket",
        ] {
            assert_eq!(proxy(&plan, direct), None, "{direct}");
        }
        for proxied in [
            "https://notinternal.example/",
            "https://example/",
            "https://10.1.2.30/",
            // Another port of a host that is only excepted on one.
            "https://storage.example/bucket",
        ] {
            assert!(proxy(&plan, proxied).is_some(), "{proxied}");
        }
        let all = ProxyPlan::resolve(
            env(&[("HTTPS_PROXY", "http://p:1"), ("NO_PROXY", "*")]),
            SystemProxy::default(),
            None,
        );
        assert_eq!(proxy(&all, "https://anything.example/"), None);
    }

    #[test]
    fn this_machine_is_never_reached_through_a_proxy() {
        let plan = ProxyPlan::resolve(
            env(&[("ALL_PROXY", "http://proxy.corp:8080")]),
            SystemProxy {
                proxy: Some("sys.corp:8080".into()),
                ..SystemProxy::default()
            },
            None,
        );
        for local in [
            "http://localhost:8080/",
            "http://127.0.0.1:9000/",
            "http://127.8.9.1/",
            "http://[::1]:8080/",
        ] {
            assert_eq!(proxy(&plan, local), None, "{local}");
        }
    }

    #[test]
    fn the_environment_wins_over_the_windows_settings() {
        let system = SystemProxy {
            proxy: Some("sys.corp:8080".into()),
            pac_url: Some("http://wpad.corp/proxy.pac".into()),
            ..SystemProxy::default()
        };
        let asked = Arc::new(AtomicU32::new(0));
        let counter = asked.clone();
        let auto: AutoProxy = Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Some("pac.corp:8080".into())
        });
        let plan = ProxyPlan::resolve(
            env(&[("HTTPS_PROXY", "http://env.corp:8080")]),
            system,
            Some(auto),
        );
        assert_eq!(
            proxy(&plan, "https://segcap.example.com/").as_deref(),
            Some("http://env.corp:8080/")
        );
        // An http:// target has no proxy in this environment: direct,
        // not the Windows one.
        assert_eq!(proxy(&plan, "http://segcap.example.com/"), None);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_windows_manual_proxy_and_its_exceptions() {
        let plan = ProxyPlan::resolve(
            env(&[]),
            SystemProxy {
                proxy: Some("proxy.corp:8080".into()),
                bypass: Some("*.corp.example;10.*;<local>".into()),
                ..SystemProxy::default()
            },
            None,
        );
        assert_eq!(
            proxy(&plan, "https://segcap.example.com/").as_deref(),
            Some("http://proxy.corp:8080/")
        );
        assert_eq!(
            plan.route(&url("https://segcap.example.com/")).1,
            Source::SystemSettings
        );
        for direct in [
            "https://files.corp.example/",
            "https://10.20.30.40/",
            // <local>: a name without a dot.
            "https://fileserver/",
        ] {
            assert_eq!(proxy(&plan, direct), None, "{direct}");
        }
        assert!(proxy(&plan, "https://corp.example.org/").is_some());
        assert_eq!(plan.summary(), "proxy from the Windows proxy settings");
    }

    #[test]
    fn a_windows_proxy_per_protocol() {
        let plan = ProxyPlan::resolve(
            env(&[]),
            SystemProxy {
                proxy: Some("http=web.corp:80;https=secure.corp:443;ftp=ftp.corp:21".into()),
                ..SystemProxy::default()
            },
            None,
        );
        assert_eq!(
            proxy(&plan, "https://a.example/").as_deref(),
            Some("http://secure.corp:443/")
        );
        assert_eq!(
            proxy(&plan, "http://a.example/").as_deref(),
            Some("http://web.corp/")
        );
        // Only http is listed: https goes direct, as in Windows.
        let only_http = ProxyPlan::resolve(
            env(&[]),
            SystemProxy {
                proxy: Some("http=web.corp:80".into()),
                ..SystemProxy::default()
            },
            None,
        );
        assert_eq!(proxy(&only_http, "https://a.example/"), None);
    }

    #[test]
    fn automatic_configuration_is_asked_once_per_host_and_falls_back() {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = asked.clone();
        let auto: AutoProxy = Arc::new(move |target| {
            log.lock().unwrap().push(target.to_string());
            // The script sends storage through a proxy and has no
            // answer for anything else.
            target
                .contains("storage.example")
                .then(|| "pac1.corp:8080;pac2.corp:8080".to_string())
        });
        let plan = ProxyPlan::resolve(
            env(&[]),
            SystemProxy {
                pac_url: Some("http://wpad.corp/proxy.pac".into()),
                proxy: Some("manual.corp:3128".into()),
                ..SystemProxy::default()
            },
            Some(auto),
        );
        let target = "https://storage.example/bucket/key?X-Amz-Signature=secret";
        assert_eq!(
            proxy(&plan, target).as_deref(),
            Some("http://pac1.corp:8080/")
        );
        assert_eq!(plan.route(&url(target)).1, Source::AutoConfig);
        assert_eq!(
            proxy(&plan, "https://storage.example/other").as_deref(),
            Some("http://pac1.corp:8080/")
        );
        // Asked once for the host, and never shown the path or the
        // query of a presigned URL.
        assert_eq!(
            *asked.lock().unwrap(),
            vec!["https://storage.example:443/".to_string()]
        );
        // No answer from the script: the manual proxy.
        assert_eq!(
            proxy(&plan, "https://segcap.example.com/").as_deref(),
            Some("http://manual.corp:3128/")
        );
        assert_eq!(plan.summary(), "proxy from Windows automatic configuration");
        assert!(plan.unsupported().is_empty());
    }

    #[test]
    fn what_is_not_supported_is_said_and_left_out() {
        // A setup script and nothing to run it with.
        let pac = ProxyPlan::resolve(
            env(&[]),
            SystemProxy {
                auto_detect: true,
                ..SystemProxy::default()
            },
            None,
        );
        assert_eq!(pac.unsupported(), [Unsupported::AutoConfig]);
        assert_eq!(proxy(&pac, "https://a.example/"), None);
        assert!(pac.unsupported()[0].message().contains("HTTPS_PROXY"));

        // SOCKS, in the environment and in Windows.
        let socks = ProxyPlan::resolve(
            env(&[("ALL_PROXY", "socks5://127.0.0.1:1080")]),
            SystemProxy::default(),
            None,
        );
        assert_eq!(socks.unsupported(), [Unsupported::Socks("ALL_PROXY")]);
        assert_eq!(proxy(&socks, "https://a.example/"), None);
        let windows = ProxyPlan::resolve(
            env(&[]),
            SystemProxy {
                proxy: Some("socks=socks.corp:1080".into()),
                ..SystemProxy::default()
            },
            None,
        );
        assert_eq!(
            windows.unsupported(),
            [Unsupported::Socks("the Windows proxy settings")]
        );
        assert_eq!(proxy(&windows, "https://a.example/"), None);

        let garbage = ProxyPlan::resolve(
            env(&[("HTTPS_PROXY", "http://")]),
            SystemProxy::default(),
            None,
        );
        assert_eq!(
            garbage.unsupported(),
            [Unsupported::Unreadable("HTTPS_PROXY")]
        );
    }

    #[test]
    fn credentials_stay_in_the_proxy_url_and_out_of_the_summary() {
        let plan = ProxyPlan::resolve(
            env(&[("HTTPS_PROXY", "http://user:s3cret@proxy.corp:8080")]),
            SystemProxy::default(),
            None,
        );
        let p = plan.proxy_for(&url("https://a.example/")).unwrap();
        assert_eq!(p.username(), "user");
        assert_eq!(p.password(), Some("s3cret"));
        assert!(!plan.summary().contains("s3cret"));
        assert!(!format!("{plan:?}").contains("s3cret"));
    }

    #[test]
    fn wildcards() {
        assert!(glob("*.corp", "a.corp"));
        assert!(glob("10.*", "10.1.2.3"));
        assert!(glob("a*c*e", "abcde"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exactly"));
        assert!(!glob("*.corp", "corp"));
        assert!(!glob("10.*", "110.1.1.1"));
        assert!(glob("*", "anything"));
    }
}
