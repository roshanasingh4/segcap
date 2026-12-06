//! The proxy settings of the signed-in Windows user.
//!
//! These are the settings of the "Proxy" page of Windows Settings (and of
//! Internet Options before it): a manual proxy with its exception list, a
//! setup script (PAC), and "automatically detect settings" (WPAD).
//! [`user_settings`] reads them as the strings Windows stores.
//!
//! A setup script is JavaScript that has to be fetched and run to learn
//! the proxy for one URL. WinHTTP does that ([`auto_proxy_for`]), so the
//! uploader does not need a script engine of its own. The call can take
//! seconds (it may download the script), so callers keep the answer for
//! a while.
//!
//! What to do with the strings is decided in `segcap_uploader::proxy`,
//! which is tested without Windows.

/// The settings as Windows stores them. Everything empty on other
/// platforms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserProxySettings {
    /// `host:port`, or `http=host:port;https=host:port`.
    pub proxy: Option<String>,
    /// `*.example.com;10.*;<local>`.
    pub bypass: Option<String>,
    /// The URL of the setup script.
    pub pac_url: Option<String>,
    /// "Automatically detect settings".
    pub auto_detect: bool,
}

/// Reads the current user's proxy settings.
pub fn user_settings() -> UserProxySettings {
    imp::user_settings()
}

/// What automatic configuration says about one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoProxyAnswer {
    /// Go through one of these: `host:port`, several separated by `;`.
    Proxy(String),
    /// The script (or the detected configuration) says to connect
    /// directly.
    Direct,
    /// No answer: the script could not be found, fetched or run.
    Failed,
}

/// Asks WinHTTP which proxy the setup script (`pac_url`) or automatic
/// detection gives for `url`. Blocks while WinHTTP works, which can be
/// seconds (it may look for and download the script): call it from a
/// thread that may block, and keep the answer for a while. Always
/// [`AutoProxyAnswer::Failed`] on other platforms.
///
/// The script is first asked for without the user's Windows credentials.
/// Only if the server that holds it answers that a sign-in is needed
/// (`ERROR_WINHTTP_LOGIN_FAILURE`) is it asked again with them; any other
/// failure is final.
pub fn auto_proxy_for(url: &str, pac_url: Option<&str>, auto_detect: bool) -> AutoProxyAnswer {
    imp::auto_proxy_for(url, pac_url, auto_detect)
}

/// The timeouts of the WinHTTP session that fetches the setup script, in
/// milliseconds: name resolution, connect, send, receive. A server that
/// does not answer costs seconds, not minutes. Discovery itself (DHCP,
/// DNS for WPAD) is not covered; the caller bounds the whole wait.
pub const LOOKUP_TIMEOUTS_MS: [i32; 4] = [5_000, 5_000, 5_000, 10_000];

/// Whether a failed lookup is tried again with the user's credentials:
/// only when the failure was the sign-in itself.
pub fn retry_with_logon(win32_error: u32) -> bool {
    /// `ERROR_WINHTTP_LOGIN_FAILURE`.
    const LOGIN_FAILURE: u32 = 12015;
    win32_error == LOGIN_FAILURE
}

#[cfg(windows)]
mod imp {
    use super::{retry_with_logon, AutoProxyAnswer, UserProxySettings};
    use std::ffi::c_void;
    use windows::core::{w, BOOL, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl,
        WinHttpOpen, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NO_PROXY,
        WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS,
        WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
        WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
    };

    /// Copies a string WinHTTP allocated and frees it.
    ///
    /// # Safety
    /// `s` is null or a NUL terminated string allocated with
    /// `GlobalAlloc`, not used again by the caller.
    unsafe fn take(s: PWSTR) -> Option<String> {
        if s.is_null() {
            return None;
        }
        // SAFETY: see the function's contract.
        unsafe {
            let text = s.to_string().ok();
            let _ = GlobalFree(Some(HGLOBAL(s.0.cast::<c_void>())));
            text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
        }
    }

    pub fn user_settings() -> UserProxySettings {
        let mut raw = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
        // SAFETY: `raw` is a valid out structure; the strings it comes
        // back with are ours to free, which `take` does.
        unsafe {
            if WinHttpGetIEProxyConfigForCurrentUser(&mut raw).is_err() {
                return UserProxySettings::default();
            }
            UserProxySettings {
                auto_detect: raw.fAutoDetect.as_bool(),
                pac_url: take(raw.lpszAutoConfigUrl),
                proxy: take(raw.lpszProxy),
                bypass: take(raw.lpszProxyBypass),
            }
        }
    }

    pub fn auto_proxy_for(url: &str, pac_url: Option<&str>, auto_detect: bool) -> AutoProxyAnswer {
        if pac_url.is_none() && !auto_detect {
            return AutoProxyAnswer::Failed;
        }
        let url = HSTRING::from(url);
        let pac = pac_url.map(HSTRING::from);
        // SAFETY: plain WinHTTP calls with strings that outlive them; the
        // session handle is closed and returned strings are freed.
        unsafe {
            let session = WinHttpOpen(
                w!("segcap"),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            );
            if session.is_null() {
                return AutoProxyAnswer::Failed;
            }
            // Fetching the script is bounded: WinHTTP's own defaults
            // allow it a minute and more per step.
            let [resolve, connect, send, receive] = super::LOOKUP_TIMEOUTS_MS;
            let _ = WinHttpSetTimeouts(session, resolve, connect, send, receive);
            let mut answer = AutoProxyAnswer::Failed;
            // First without sending the user's Windows credentials to
            // whoever serves the script; with them only if that server
            // asked for a sign-in.
            for logon in [false, true] {
                let mut options = WINHTTP_AUTOPROXY_OPTIONS {
                    fAutoLogonIfChallenged: BOOL::from(logon),
                    ..Default::default()
                };
                if auto_detect {
                    options.dwFlags |= WINHTTP_AUTOPROXY_AUTO_DETECT;
                    options.dwAutoDetectFlags =
                        WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
                }
                if let Some(pac) = &pac {
                    options.dwFlags |= WINHTTP_AUTOPROXY_CONFIG_URL;
                    options.lpszAutoConfigUrl = PCWSTR(pac.as_ptr());
                }
                let mut info = WINHTTP_PROXY_INFO::default();
                match WinHttpGetProxyForUrl(session, &url, &mut options, &mut info) {
                    Ok(()) => {
                        let proxy = take(info.lpszProxy);
                        let _ = take(info.lpszProxyBypass);
                        // A script that returns "DIRECT" succeeds with
                        // no proxy: that is an answer, not a failure.
                        answer = match proxy.filter(|list| !list.trim().is_empty()) {
                            Some(list) if info.dwAccessType != WINHTTP_ACCESS_TYPE_NO_PROXY => {
                                AutoProxyAnswer::Proxy(list)
                            }
                            _ => AutoProxyAnswer::Direct,
                        };
                        break;
                    }
                    // The Win32 code is the low word of the HRESULT.
                    Err(e) if !logon && retry_with_logon((e.code().0 as u32) & 0xFFFF) => {}
                    Err(_) => break,
                }
            }
            let _ = WinHttpCloseHandle(session);
            answer
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::UserProxySettings;

    pub fn user_settings() -> UserProxySettings {
        UserProxySettings::default()
    }

    pub fn auto_proxy_for(
        _url: &str,
        _pac_url: Option<&str>,
        _auto_detect: bool,
    ) -> super::AutoProxyAnswer {
        super::AutoProxyAnswer::Failed
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn other_platforms_have_no_system_proxy() {
        assert_eq!(user_settings(), UserProxySettings::default());
        assert_eq!(
            auto_proxy_for("https://example.com/", Some("http://wpad/x.pac"), true),
            AutoProxyAnswer::Failed
        );
    }

    #[test]
    fn fetching_the_script_is_bounded_to_seconds() {
        for ms in LOOKUP_TIMEOUTS_MS {
            assert!((1_000..=10_000).contains(&ms), "{ms}");
        }
    }

    #[test]
    fn credentials_are_only_sent_after_a_login_failure() {
        // ERROR_WINHTTP_LOGIN_FAILURE.
        assert!(retry_with_logon(12015));
        // Not found, timed out, bad script, no WPAD: final.
        for other in [0, 12002, 12007, 12029, 12166, 12167, 12180] {
            assert!(!retry_with_logon(other), "{other}");
        }
    }
}
