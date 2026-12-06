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

/// Asks WinHTTP which proxy the setup script (`pac_url`) or automatic
/// detection gives for `url`. Returns the proxy list (`host:port`,
/// several separated by `;`), or `None` when the answer is a direct
/// connection or the script could not be found or run. Blocks while
/// WinHTTP works. Always `None` on other platforms.
pub fn auto_proxy_for(url: &str, pac_url: Option<&str>, auto_detect: bool) -> Option<String> {
    imp::auto_proxy_for(url, pac_url, auto_detect)
}

#[cfg(windows)]
mod imp {
    use super::UserProxySettings;
    use std::ffi::c_void;
    use windows::core::{w, BOOL, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl,
        WinHttpOpen, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_AUTO_DETECT,
        WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_AUTO_DETECT_TYPE_DHCP,
        WINHTTP_AUTO_DETECT_TYPE_DNS_A, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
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

    pub fn auto_proxy_for(url: &str, pac_url: Option<&str>, auto_detect: bool) -> Option<String> {
        if pac_url.is_none() && !auto_detect {
            return None;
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
                return None;
            }
            let mut answer = None;
            // First without sending the user's Windows credentials to
            // whoever serves the script; only if that fails, with them.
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
                if WinHttpGetProxyForUrl(session, &url, &mut options, &mut info).is_ok() {
                    let proxy = take(info.lpszProxy);
                    let _ = take(info.lpszProxyBypass);
                    answer = proxy;
                    break;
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
    ) -> Option<String> {
        None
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
            None
        );
    }
}
