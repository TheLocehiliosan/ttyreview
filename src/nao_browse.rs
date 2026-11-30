//! Fetch NAO archive browse pages via Chromium CDP.
//!
//! Cloudflare clearance is handled in-browser on a persistent profile; there is
//! no separate unlock command.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chromiumoxide::browser::{Browser, BrowserConfig};
use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout, Instant};

use crate::config::{config_path, APP_NAME};

/// Persistent Chromium user-data-dir so clearance cookies persist across searches.
pub const PROFILE_DIR: &str = "nao-chromium-profile";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const CLEARANCE_TIMEOUT: Duration = Duration::from_secs(180);
const BROWSE_SETTLE: Duration = Duration::from_secs(2);
/// Close Chromium after this quiet period with no queued browse jobs.
const SESSION_IDLE: Duration = Duration::from_secs(3);

struct BrowseJob {
    url: String,
    reply: oneshot::Sender<Result<String>>,
}

/// Shared job queue into a single Chromium worker (one profile process).
fn browse_job_tx() -> mpsc::UnboundedSender<BrowseJob> {
    static TX: OnceLock<mpsc::UnboundedSender<BrowseJob>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(browser_worker(rx));
        tx
    })
    .clone()
}

fn config_dir() -> Result<PathBuf> {
    let cfg = config_path()?;
    Ok(cfg
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".").join(APP_NAME)))
}

fn chromium_profile_dir() -> Result<PathBuf> {
    Ok(config_dir()?.join(PROFILE_DIR))
}

fn ensure_chromium_profile_dir() -> Result<PathBuf> {
    let path = chromium_profile_dir()?;
    fs::create_dir_all(&path)
        .with_context(|| format!("creating Chromium profile {}", path.display()))?;
    Ok(path)
}

/// Resolve a Chromium-family browser binary.
///
/// Order: `$TTYREVIEW_BROWSER`, then common PATH names / app bundle paths.
pub fn find_browser() -> Result<PathBuf> {
    if let Ok(path) = env::var("TTYREVIEW_BROWSER") {
        let p = PathBuf::from(path.trim());
        if p.is_file() {
            return Ok(p);
        }
        bail!(
            "TTYREVIEW_BROWSER is set but not a file: {}",
            p.display()
        );
    }

    for candidate in browser_candidates() {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    bail!(
        "no Chromium-based browser found (Chrome, Chromium, Edge, Brave, or Vivaldi).\n\
         Install one, or set TTYREVIEW_BROWSER to the browser executable path."
    )
}

fn browser_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();

    let path_names = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
        "msedge",
        "brave",
        "brave-browser",
        "vivaldi",
        "vivaldi-stable",
    ];
    for name in path_names {
        if let Some(p) = which(name) {
            out.push(p);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let apps = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Vivaldi.app/Contents/MacOS/Vivaldi",
        ];
        for p in apps {
            out.push(PathBuf::from(p));
        }
        if let Some(home) = dirs::home_dir() {
            for rel in [
                "Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "Applications/Chromium.app/Contents/MacOS/Chromium",
                "Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                "Applications/Vivaldi.app/Contents/MacOS/Vivaldi",
            ] {
                out.push(home.join(rel));
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let local = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let program = env::var_os("PROGRAMFILES").map(PathBuf::from);
        let program_x86 = env::var_os("PROGRAMFILES(X86)").map(PathBuf::from);
        let rels = [
            r"Google\Chrome\Application\chrome.exe",
            r"Chromium\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
            r"Vivaldi\Application\vivaldi.exe",
        ];
        for base in [local, program, program_x86].into_iter().flatten() {
            for rel in rels {
                out.push(base.join(rel));
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
            "/usr/bin/microsoft-edge-stable",
            "/usr/bin/brave-browser",
            "/usr/bin/vivaldi",
            "/snap/bin/chromium",
        ] {
            out.push(PathBuf::from(p));
        }
    }

    out
}

fn which(name: &str) -> Option<PathBuf> {
    let Ok(path) = env::var("PATH") else {
        return None;
    };
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn looks_challenged_html(html: &str) -> bool {
    html.contains("Just a moment")
        || html.contains("cf-browser-verification")
        || html.contains("Enable JavaScript and cookies to continue")
}

async fn page_still_challenged(page: &chromiumoxide::Page) -> Result<bool> {
    if let Ok(title) = page
        .evaluate("document.title")
        .await
        .and_then(|v| v.into_value::<String>().map_err(Into::into))
    {
        if title.to_ascii_lowercase().contains("just a moment") {
            return Ok(true);
        }
    }
    let html = page.content().await.context("reading page HTML")?;
    Ok(looks_challenged_html(&html))
}

async fn launch_browser(
    browser_path: &Path,
    profile_dir: &Path,
) -> Result<(Browser, tokio::task::JoinHandle<()>)> {
    // chromiumoxide's DEFAULT_ARGS include `--enable-automation`, which Cloudflare
    // detects and re-challenges in a loop. Disable defaults and pass a minimal set.
    let config = BrowserConfig::builder()
        .chrome_executable(browser_path)
        .user_data_dir(profile_dir)
        .viewport(None)
        .hide()
        .disable_default_args()
        .with_head()
        .arg("no-first-run")
        .arg("no-default-browser-check")
        .arg("disable-default-apps")
        .arg("disable-popup-blocking")
        .arg("disable-sync")
        .arg("disable-background-networking")
        .arg("disable-client-side-phishing-detection")
        .arg("disable-component-extensions-with-background-pages")
        .arg("disable-hang-monitor")
        .arg("disable-prompt-on-repost")
        .arg("disable-ipc-flooding-protection")
        .arg("metrics-recording-only")
        .arg("use-mock-keychain")
        .arg(("password-store", "basic"))
        .arg(("disable-features", "TranslateUI"))
        .build()
        .map_err(|e| anyhow::anyhow!("browser config: {e}"))?;

    let (browser, mut handler) = Browser::launch(config)
        .await
        .context("launching Chromium browser (is another ttyreview Chrome using the NAO profile?)")?;

    let handler_task = tokio::spawn(async move {
        while let Some(h) = handler.next().await {
            if h.is_err() {
                break;
            }
        }
    });
    Ok((browser, handler_task))
}

async fn open_stealth_page(browser: &Browser, url: &str) -> Result<chromiumoxide::Page> {
    let page = browser
        .new_page("about:blank")
        .await
        .context("opening blank page for stealth setup")?;
    page.enable_stealth_mode_with_agent("")
        .await
        .context("enabling stealth mode")?;
    page.goto(url)
        .await
        .with_context(|| format!("navigating to {url}"))?;
    Ok(page)
}

async fn scrape_cleared_html(browser: &Browser, url: &str) -> Result<String> {
    let page = open_stealth_page(browser, url).await?;

    // Do not eprintln here: the TUI owns the terminal; stderr would garble the UI.
    let deadline = Instant::now() + CLEARANCE_TIMEOUT;
    let html = loop {
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for Cloudflare clearance on {url} after {}s",
                CLEARANCE_TIMEOUT.as_secs()
            );
        }

        if !page_still_challenged(&page).await? {
            sleep(BROWSE_SETTLE).await;
            if !page_still_challenged(&page).await? {
                break page.content().await.context("reading cleared page HTML")?;
            }
        }

        sleep(POLL_INTERVAL).await;
    };

    let _ = page.close().await;
    Ok(html)
}

async fn shutdown_browser(mut browser: Browser, handler_task: tokio::task::JoinHandle<()>) {
    let _ = browser.close().await;
    let _ = browser.wait().await;
    handler_task.abort();
}

async fn ensure_session(
    session: &mut Option<(Browser, tokio::task::JoinHandle<()>)>,
) -> Result<&Browser> {
    if session.is_none() {
        let browser_path = find_browser()?;
        let profile_dir = ensure_chromium_profile_dir()?;
        *session = Some(launch_browser(&browser_path, &profile_dir).await?);
    }
    Ok(&session.as_ref().expect("session just ensured").0)
}

async fn browser_worker(mut rx: mpsc::UnboundedReceiver<BrowseJob>) {
    let mut session: Option<(Browser, tokio::task::JoinHandle<()>)> = None;

    loop {
        let job = if session.is_some() {
            match timeout(SESSION_IDLE, rx.recv()).await {
                Ok(job) => job,
                Err(_) => {
                    if let Some((browser, handler)) = session.take() {
                        shutdown_browser(browser, handler).await;
                    }
                    continue;
                }
            }
        } else {
            rx.recv().await
        };

        let Some(job) = job else {
            if let Some((browser, handler)) = session.take() {
                shutdown_browser(browser, handler).await;
            }
            break;
        };

        let result = match ensure_session(&mut session).await {
            Ok(_) => {
                // Re-borrow after ensure; scrape may fail if the process died.
                let browser = &session.as_ref().expect("ensured").0;
                match scrape_cleared_html(browser, &job.url).await {
                    Ok(html) => Ok(html),
                    Err(e) => {
                        // Drop a dead session so the next job relaunches.
                        if let Some((browser, handler)) = session.take() {
                            shutdown_browser(browser, handler).await;
                        }
                        Err(e)
                    }
                }
            }
            Err(e) => Err(e),
        };

        let _ = job.reply.send(result);
    }
}

/// Fetch a NAO browse URL via Chromium CDP.
///
/// Jobs share one Chromium process on the persistent profile: the first caller
/// launches the browser, later callers reuse it (queued), and it closes after a
/// short idle when the queue is empty.
pub async fn fetch_browse_html(url: &str) -> Result<String> {
    let (reply_tx, reply_rx) = oneshot::channel();
    browse_job_tx()
        .send(BrowseJob {
            url: url.to_string(),
            reply: reply_tx,
        })
        .map_err(|_| anyhow::anyhow!("NAO Chromium worker stopped"))?;
    reply_rx
        .await
        .map_err(|_| anyhow::anyhow!("NAO Chromium worker dropped browse reply"))?
}
