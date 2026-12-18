//! Self-contained GitHub Releases update checker with letter-suffix semver support
//! (`0.4.0 < 0.4.0a < 0.4.0b < 0.4.1`) and `/releases` fallback when no non-prerelease `/latest` exists.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use mono_core::updater::{UpdateInfo, UpdateState};
use windows_sys::Win32::Networking::WinInet::{
    InternetCloseHandle, InternetOpenUrlW, InternetOpenW, InternetReadFile,
    INTERNET_FLAG_NO_CACHE_WRITE, INTERNET_FLAG_RELOAD, INTERNET_FLAG_SECURE,
    INTERNET_OPEN_TYPE_PRECONFIG,
};

use crate::config::is_release_newer;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct UpdaterHandle {
    state: Arc<Mutex<UpdateState>>,
    trigger: Arc<AtomicBool>,
}

impl UpdaterHandle {
    pub fn spawn(
        repo: &'static str,
        current_version: &'static str,
        enabled_fn: impl Fn() -> bool + Send + 'static,
        stop_fn: impl Fn() -> bool + Send + 'static,
        on_update: impl Fn() + Send + 'static,
    ) -> Self {
        let state = Arc::new(Mutex::new(UpdateState::default()));
        let trigger = Arc::new(AtomicBool::new(false));
        let user_agent = format!(
            "{}/{}",
            repo.split('/').next_back().unwrap_or("monocap"),
            current_version
        );

        let st = state.clone();
        let trig = trigger.clone();
        thread::spawn(move || {
            let mut waited = 0u32;
            while waited < 60 && !stop_fn() {
                if trig.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
                waited += 1;
            }

            let mut last_auto_check: Option<Instant> = None;
            while !stop_fn() {
                let manual = trig.swap(false, Ordering::Relaxed);
                let auto_due = enabled_fn()
                    && last_auto_check
                        .map(|t| t.elapsed() >= Duration::from_secs(6 * 3600))
                        .unwrap_or(true);

                if manual || auto_due {
                    if let Ok(mut g) = st.lock() {
                        g.checking = true;
                        g.last_error = None;
                    }
                    on_update();

                    match fetch_latest_release(repo, current_version, &user_agent) {
                        Ok(info) => {
                            if let Ok(mut g) = st.lock() {
                                g.checking = false;
                                g.checked_once = true;
                                g.info = Some(info);
                                g.last_error = None;
                            }
                        }
                        Err(err) => {
                            if let Ok(mut g) = st.lock() {
                                g.checking = false;
                                g.checked_once = true;
                                g.last_error = Some(err);
                            }
                        }
                    }
                    last_auto_check = Some(Instant::now());
                    on_update();
                }

                for _ in 0..20 {
                    if stop_fn() || trig.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            }
        });

        Self { state, trigger }
    }

    pub fn disabled() -> Self {
        Self {
            state: Arc::new(Mutex::new(UpdateState::default())),
            trigger: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn check_now(&self) {
        self.trigger.store(true, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> UpdateState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

fn fetch_latest_release(
    repo: &str,
    current_version: &str,
    user_agent: &str,
) -> Result<UpdateInfo, String> {
    let latest_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    if let Ok(body) = wininet_get(&latest_url, user_agent) {
        if let Ok(info) = parse_release_json(&body, repo, current_version) {
            return Ok(info);
        }
    }

    let list_url = format!("https://api.github.com/repos/{repo}/releases?per_page=1");
    let body = wininet_get(&list_url, user_agent)?;
    parse_release_json(&body, repo, current_version)
}

fn parse_release_json(
    body: &str,
    repo: &str,
    current_version: &str,
) -> Result<UpdateInfo, String> {
    let val: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid JSON: {e}"))?;
    let entry = if let Some(arr) = val.as_array() {
        arr.first().ok_or_else(|| "No releases found".to_string())?
    } else {
        &val
    };

    let tag = entry
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "No release tag found".to_string())?
        .trim()
        .to_string();

    let html_url = entry
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/latest"));

    let is_newer = is_release_newer(&tag, current_version);
    Ok(UpdateInfo {
        latest_tag: tag,
        release_url: html_url,
        is_newer,
    })
}

fn wininet_get(url: &str, user_agent: &str) -> Result<String, String> {
    unsafe {
        let ua_w = to_wide(user_agent);
        let h_inet = InternetOpenW(
            ua_w.as_ptr(),
            INTERNET_OPEN_TYPE_PRECONFIG,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_inet.is_null() {
            return Err("InternetOpenW failed".to_string());
        }

        let headers = "Accept: application/vnd.github+json\r\n";
        let headers_w = to_wide(headers);
        let url_w = to_wide(url);
        let flags = INTERNET_FLAG_SECURE | INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE;

        let h_url = InternetOpenUrlW(
            h_inet,
            url_w.as_ptr(),
            headers_w.as_ptr(),
            headers_w.len().saturating_sub(1) as u32,
            flags,
            0,
        );
        if h_url.is_null() {
            InternetCloseHandle(h_inet);
            return Err("Request failed".to_string());
        }

        let mut buf = Vec::with_capacity(8192);
        let mut chunk = [0u8; 4096];
        loop {
            let mut read: u32 = 0;
            let ok = InternetReadFile(
                h_url,
                chunk.as_mut_ptr() as *mut _,
                chunk.len() as u32,
                &mut read,
            );
            if ok == 0 || read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read as usize]);
            if buf.len() > 256 * 1024 {
                break;
            }
        }

        InternetCloseHandle(h_url);
        InternetCloseHandle(h_inet);

        String::from_utf8(buf).map_err(|_| "Non-UTF8 response".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_release_handles_object_and_prerelease_array() {
        let obj = r#"{"tag_name":"v0.4.0b","html_url":"https://github.com/a/b/releases/tag/v0.4.0b"}"#;
        let i1 = parse_release_json(obj, "a/b", "0.4.0a").unwrap();
        assert!(i1.is_newer);
        assert_eq!(i1.latest_tag, "v0.4.0b");

        let i2 = parse_release_json(obj, "a/b", "0.4.0b").unwrap();
        assert!(!i2.is_newer);

        let arr = r#"[{"tag_name":"v0.4.1","prerelease":true}]"#;
        let i3 = parse_release_json(arr, "a/b", "0.4.0b").unwrap();
        assert!(i3.is_newer);
    }
}
