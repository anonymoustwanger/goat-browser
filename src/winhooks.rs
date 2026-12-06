//! Windows-only: hooks the ad blocker into WebView2's network layer.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use webview2_com::{take_pwstr, Microsoft::Web::WebView2::Win32::*, ProcessFailedEventHandler, WebResourceRequestedEventHandler};
use windows::core::{w, Interface, HSTRING, PWSTR};
use wry::WebViewExtWindows;

use crate::adblock::{host_of, AdBlock};

/// WebView2 resource context → filter-list request type.
fn request_type(ctx: COREWEBVIEW2_WEB_RESOURCE_CONTEXT, url: &str, page_host: &str) -> &'static str {
    match ctx {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => {
            // The tab's own page vs. an embedded frame (ad iframes are documents too).
            if host_of(url) == page_host { "document" } else { "sub_frame" }
        }
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_CSP_VIOLATION_REPORT => "csp_report",
        _ => "other",
    }
}

/// Every request the page makes is checked against the filter engine; blocked ones get an
/// empty 403. `page_url` is the tab's current page (kept current by the navigation handler).
pub fn install_adblock(
    webview: &wry::WebView,
    sh: Arc<crate::shared::Shared>,
    page_url: Arc<Mutex<String>>,
    blocked: Arc<AtomicU32>,
    on_block: impl Fn(u32) + 'static,
) {
    let ab: Arc<AdBlock> = sh.adblock.clone();
    unsafe {
        let core = webview.webview();
        let env = webview.environment();
        let filter = HSTRING::from("*");
        let added = match core.cast::<ICoreWebView2_22>() {
            // Newer runtimes: also see requests from iframes and workers.
            Ok(c22) => c22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                &filter,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                // Pages and frames only. Intercepting service-worker / shared-worker requests can stall
                // WebView2 (Google search uses a service worker).
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT,
            ),
            Err(_) => core.AddWebResourceRequestedFilter(&filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL),
        };
        crate::crashlog::debug(format!("adblock hook: filter {}", match &added { Ok(_) => "added".to_string(), Err(e) => format!("FAILED {e}") }));
        if added.is_err() {
            return;
        }
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let _g = crate::crashlog::Scope::new("ad-block request check");
            let request = args.Request()?;
            let mut uri = PWSTR::null();
            request.Uri(&mut uri)?;
            let uri = take_pwstr(uri);
            if !uri.starts_with("http") {
                return Ok(());
            }
            let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
            let _ = args.ResourceContext(&mut ctx);
            let page = page_url.lock().map(|h| h.clone()).unwrap_or_default();
            let rtype = request_type(ctx, &uri, &host_of(&page));
            let np = sh.net_privacy.try_read().map(|g| *g).unwrap_or_default();
            let page_site = crate::privacy::site_of(&host_of(&page));
            let req_site = crate::privacy::site_of(&host_of(&uri));
            let req_host = host_of(&uri);
            // An extension's own server (e.g. RoPro's ropro.io), even when called from a page.
            // (Only for other sites: a site's own trackers on its own pages are still blocked.)
            let ext_site = page_site != req_site && sh.ext_sites.try_read().is_ok_and(|l| l.iter().any(|h| req_host == *h || req_host.ends_with(&format!(".{h}"))));
            let third_party = rtype != "document" && !page_site.is_empty() && !crate::privacy::related_sites(&page_site, &req_site) && !ext_site;
            let allowed_here = !ab.active_on(&host_of(&page));
            // Privacy headers (Goat's onBeforeSendHeaders).
            if let Ok(h) = request.Headers() {
                let _ = h.SetHeader(w!("Sec-GPC"), w!("1"));
                let _ = h.SetHeader(w!("DNT"), w!("1"));
                if np.strip_hints {
                    for name in [w!("Sec-CH-UA-Full-Version-List"), w!("Sec-CH-UA-Platform-Version"), w!("Sec-CH-UA-Arch"), w!("Sec-CH-UA-Bitness"), w!("Sec-CH-UA-Model"), w!("Sec-CH-UA-WoW64"), w!("Sec-CH-UA-Full-Version"), w!("Sec-CH-Device-Memory"), w!("Device-Memory")] {
                        let _ = h.RemoveHeader(name);
                    }
                }
                if third_party && np.block_cookies {
                    let _ = h.RemoveHeader(w!("Cookie"));
                }
                if np.trim_referrers {
                    let mut v = PWSTR::null();
                    if h.GetHeader(w!("Referer"), &mut v).is_ok() && !v.is_null() {
                        let r = take_pwstr(v);
                        if crate::privacy::site_of(&host_of(&r)) != req_site {
                            if rtype == "document" {
                                let _ = h.RemoveHeader(w!("Referer"));
                            } else {
                                let origin = r.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
                                let _ = h.SetHeader(w!("Referer"), &HSTRING::from(format!("{origin}/")));
                            }
                        }
                    }
                }
                if np.block_prefetch {
                    let mut v = PWSTR::null();
                    let purpose = if h.GetHeader(w!("Sec-Purpose"), &mut v).is_ok() && !v.is_null() { take_pwstr(v) } else { String::new() };
                    if purpose.contains("prefetch") || purpose.contains("prerender") {
                        let response = env.CreateWebResourceResponse(None, 403, w!("Preloading off"), w!(""))?;
                        args.SetResponse(&response)?;
                        return Ok(());
                    }
                }
            }
            if np.block_fonts && rtype == "font" && third_party && !allowed_here {
                let response = env.CreateWebResourceResponse(None, 403, w!("Blocked font"), w!(""))?;
                args.SetResponse(&response)?;
                return Ok(());
            }
            // Requests an extension makes itself (its pages, frames and fetches) skip the blocker.
            if np.skip_extensions {
                let from_ext = uri.starts_with("chrome-extension:") || page.starts_with("chrome-extension:") || request.Headers().ok().is_some_and(|h| {
                    [w!("Origin"), w!("Referer")].iter().any(|n| {
                        let mut v = PWSTR::null();
                        h.GetHeader(*n, &mut v).is_ok() && !v.is_null() && take_pwstr(v).starts_with("chrome-extension:")
                    })
                });
                if from_ext || ext_site {
                    return Ok(());
                }
            }
            let t0 = std::time::Instant::now();
            let block = ab.should_block(&uri, &page, rtype);
            let took = t0.elapsed();
            if took.as_millis() > 20 {
                crate::crashlog::debug(format!("slow check {took:?} {uri:.200}"));
            }
            if block {
                let response = env.CreateWebResourceResponse(None, 403, w!("Blocked by Goat"), w!(""))?;
                args.SetResponse(&response)?;
                crate::crashlog::note_blocked(&format!("[{rtype}] {uri}"));
                on_block(blocked.fetch_add(1, Ordering::Relaxed) + 1);
            }
            Ok(())
        }));
        let mut token = Default::default();
        let _ = core.add_WebResourceRequested(&handler, &mut token);
    }
}

/// Tell us when a tab's page stops responding or its process dies.
pub fn watch_process(webview: &wry::WebView, on_fail: impl Fn(&'static str) + 'static) {
    unsafe {
        let core = webview.webview();
        let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            let _ = args.ProcessFailedKind(&mut kind);
            on_fail(match kind {
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => "unresponsive",
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => "page process exited",
                COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => "frame process exited",
                COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => "browser process exited",
                _ => "other process failure",
            });
            Ok(())
        }));
        let mut token = Default::default();
        let _ = core.add_ProcessFailed(&handler, &mut token);
    }
}

/// Edge's built-in tracking prevention (runs inside WebView2, no per-request cost here).
pub fn set_tracking_prevention(webview: &wry::WebView, block_third_party: bool) {
    unsafe {
        let Ok(c13) = webview.webview().cast::<ICoreWebView2_13>() else { return };
        let Ok(profile) = c13.Profile() else { return };
        if let Ok(p3) = profile.cast::<ICoreWebView2Profile3>() {
            let _ = p3.SetPreferredTrackingPreventionLevel(if block_third_party { COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BALANCED } else { COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BASIC });
        }
    }
}

/// Memory saver: a background tab frees most of its memory; it comes back when shown.
pub fn set_memory_low(webview: &wry::WebView, low: bool) {
    unsafe {
        if let Ok(c19) = webview.webview().cast::<ICoreWebView2_19>() {
            let _ = c19.SetMemoryUsageTargetLevel(if low { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL });
        }
    }
}

/// CPU cores and priority for Goat and all its page processes.
/// `cores` 0 = all. `priority`: normal | above | high.
pub fn apply_cpu(webview: Option<&wry::WebView>, cores: u32, priority: &str) {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, SetPriorityClass, SetProcessAffinityMask, ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS,
        NORMAL_PRIORITY_CLASS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
    };
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(64) as u32;
    let use_n = if cores == 0 || cores >= n { n } else { cores };
    let mask: usize = if use_n >= 64 { usize::MAX } else { (1usize << use_n) - 1 };
    let class = match priority {
        "high" => HIGH_PRIORITY_CLASS,
        "above" => ABOVE_NORMAL_PRIORITY_CLASS,
        _ => NORMAL_PRIORITY_CLASS,
    };
    unsafe {
        let me = GetCurrentProcess();
        let _ = SetProcessAffinityMask(me, mask);
        let _ = SetPriorityClass(me, class);
        let Some(wv) = webview else { return };
        let Ok(env8) = wv.environment().cast::<ICoreWebView2Environment8>() else { return };
        let Ok(list) = env8.GetProcessInfos() else { return };
        let mut count = 0u32;
        let _ = list.Count(&mut count);
        for i in 0..count {
            let Ok(info) = list.GetValueAtIndex(i) else { continue };
            let mut pid = 0i32;
            if info.ProcessId(&mut pid).is_err() || pid <= 0 {
                continue;
            }
            if let Ok(h) = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid as u32) {
                let _ = SetProcessAffinityMask(h, mask);
                let _ = SetPriorityClass(h, class);
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
    }
}

/// The ids WebView2 gave the loaded extensions: (name, id).
pub fn query_extensions(webview: &wry::WebView, done: impl FnOnce(Vec<(String, String)>) + 'static) {
    unsafe {
        let Ok(c13) = webview.webview().cast::<ICoreWebView2_13>() else { return };
        let Ok(profile) = c13.Profile() else { return };
        let Ok(p7) = profile.cast::<ICoreWebView2Profile7>() else { return };
        let handler = webview2_com::ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |_hr, list| {
            let mut out = Vec::new();
            if let Some(list) = list {
                let mut n = 0u32;
                let _ = list.Count(&mut n);
                for i in 0..n {
                    let Ok(ext) = list.GetValueAtIndex(i) else { continue };
                    let (mut id, mut name) = (PWSTR::null(), PWSTR::null());
                    if ext.Id(&mut id).is_ok() && ext.Name(&mut name).is_ok() {
                        out.push((take_pwstr(name), take_pwstr(id)));
                    }
                }
            }
            done(out);
            Ok(())
        }));
        let _ = p7.GetBrowserExtensions(&handler);
    }
}

/// Load (or reload) an unpacked extension now; reports its (name, id) or the error WebView2 gives.
pub fn add_extension(webview: &wry::WebView, folder: &std::path::Path, done: impl FnOnce(Result<(String, String), String>) + 'static) {
    unsafe {
        let Ok(c13) = webview.webview().cast::<ICoreWebView2_13>() else { return };
        let Ok(profile) = c13.Profile() else { return };
        let Ok(p7) = profile.cast::<ICoreWebView2Profile7>() else { return };
        let handler = webview2_com::ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, ext| {
            match (hr, ext) {
                (Ok(()), Some(ext)) => {
                    let (mut id, mut name) = (PWSTR::null(), PWSTR::null());
                    let _ = ext.Id(&mut id);
                    let _ = ext.Name(&mut name);
                    done(Ok((take_pwstr(name), take_pwstr(id))));
                }
                (Err(e), _) => done(Err(e.message().to_string())),
                _ => done(Err("no extension returned".into())),
            }
            Ok(())
        }));
        let path = HSTRING::from(folder.as_os_str());
        if let Err(e) = p7.AddBrowserExtension(&path, &handler) {
            crate::crashlog::debug(format!("AddBrowserExtension call failed: {e}"));
        }
    }
}

/// Links to apps (roblox-player:, steam:, …) started from frames or scripts: Goat asks first.
pub fn watch_external_links(webview: &wry::WebView, ask: impl Fn(String, String) + 'static) {
    unsafe {
        let Ok(c18) = webview.webview().cast::<ICoreWebView2_18>() else { return };
        let handler = webview2_com::LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let _ = args.SetCancel(true);
            let (mut u, mut o) = (PWSTR::null(), PWSTR::null());
            let uri = if args.Uri(&mut u).is_ok() { take_pwstr(u) } else { String::new() };
            let origin = if args.InitiatingOrigin(&mut o).is_ok() { take_pwstr(o) } else { String::new() };
            if !uri.is_empty() {
                ask(uri, origin);
            }
            Ok(())
        }));
        let mut token = Default::default();
        let _ = c18.add_LaunchingExternalUriScheme(&handler, &mut token);
    }
}

/// The app Windows opens a link type with (e.g. "Roblox"), or None if no app handles it.
pub fn scheme_app_name(scheme: &str) -> Option<String> {
    // Windows' own lookup first: it also knows Store/packaged apps (e.g. Claude's claude: links),
    // which have no entry in the classic registry place checked below.
    unsafe {
        use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_IS_PROTOCOL, ASSOCF_INIT_IGNOREUNKNOWN, ASSOCSTR_FRIENDLYAPPNAME, ASSOCSTR_EXECUTABLE, ASSOCSTR_APPID};
        let s = HSTRING::from(scheme);
        let ask = |what| -> Option<String> {
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            AssocQueryStringW(ASSOCF_IS_PROTOCOL | ASSOCF_INIT_IGNOREUNKNOWN, what, &s, None, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len).ok().ok()?;
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let v = String::from_utf16_lossy(&buf[..n]);
            (!v.trim().is_empty()).then_some(v)
        };
        if ask(ASSOCSTR_EXECUTABLE).is_some() || ask(ASSOCSTR_APPID).is_some() {
            let name = ask(ASSOCSTR_FRIENDLYAPPNAME).unwrap_or_else(|| scheme.to_string());
            return Some(name.trim_end_matches(".exe").to_string());
        }
    }
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CLASSES_ROOT, RRF_RT_REG_SZ};
    let read = |key: &str, value: Option<&str>| -> Option<String> {
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        let k = HSTRING::from(key);
        let v = value.map(HSTRING::from);
        let r = unsafe {
            RegGetValueW(
                HKEY_CLASSES_ROOT,
                &k,
                v.as_ref().map(|h| windows::core::PCWSTR(h.as_ptr())).unwrap_or(windows::core::PCWSTR::null()),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut len),
            )
        };
        if r.is_err() {
            return None;
        }
        let n = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    };
    // Must be a registered link type with a command to run.
    read(&format!("{scheme}\\shell\\open\\command"), None)?;
    let name = read(scheme, Some("FriendlyTypeName")).or_else(|| read(scheme, None)).unwrap_or_default();
    let name = name.trim_start_matches("URL:").trim_start_matches("URL ").trim().trim_end_matches(" Protocol").trim().to_string();
    Some(if name.is_empty() || name.starts_with('@') { scheme.to_string() } else { name })
}

thread_local! {
    /// The right-click waiting for Goat's menu: the engine waits until we answer.
    static PENDING_MENU: std::cell::RefCell<Option<(ICoreWebView2ContextMenuRequestedEventArgs, ICoreWebView2Deferral)>> = const { std::cell::RefCell::new(None) };
}

/// Replace the engine's right-click menu with Goat's. `show` gets what was clicked;
/// answer with `finish_context_menu`.
pub fn watch_context_menu(webview: &wry::WebView, show: impl Fn(crate::shared::PageMenu) + 'static) {
    unsafe {
        let Ok(c11) = webview.webview().cast::<ICoreWebView2_11>() else { return };
        let handler = webview2_com::ContextMenuRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            finish_context_menu(None); // an older one still open
            let _ = args.SetHandled(true);
            let Ok(deferral) = args.GetDeferral() else { return Ok(()) };
            let mut m = crate::shared::PageMenu::default();
            if let Ok(t) = args.ContextMenuTarget() {
                let s = |f: &dyn Fn(*mut PWSTR) -> windows::core::Result<()>| {
                    let mut p = PWSTR::null();
                    if f(&mut p).is_ok() { take_pwstr(p) } else { String::new() }
                };
                let b = |f: &dyn Fn(*mut windows::core::BOOL) -> windows::core::Result<()>| {
                    let mut v = windows::core::BOOL(0);
                    f(&mut v).is_ok() && v.as_bool()
                };
                if b(&|v| t.HasLinkUri(v)) {
                    m.link = s(&|p| t.LinkUri(p));
                }
                if b(&|v| t.HasSourceUri(v)) {
                    m.src = s(&|p| t.SourceUri(p));
                }
                if b(&|v| t.HasSelection(v)) {
                    m.selection = s(&|p| t.SelectionText(p));
                }
                m.editable = b(&|v| t.IsEditable(v));
            }
            if let Ok(items) = args.MenuItems() {
                let mut n = 0u32;
                let _ = items.Count(&mut n);
                for i in 0..n {
                    let Ok(it) = items.GetValueAtIndex(i) else { continue };
                    let mut kind = COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_COMMAND;
                    let _ = it.Kind(&mut kind);
                    if kind != COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_COMMAND {
                        continue;
                    }
                    let (mut name, mut label) = (PWSTR::null(), PWSTR::null());
                    let name = if it.Name(&mut name).is_ok() { take_pwstr(name) } else { String::new() };
                    let label = if it.Label(&mut label).is_ok() { take_pwstr(label) } else { String::new() };
                    let mut id = 0i32;
                    let _ = it.CommandId(&mut id);
                    let mut en = windows::core::BOOL(1);
                    let _ = it.IsEnabled(&mut en);
                    m.native.push((name, label.replace('&', ""), id, en.as_bool()));
                }
            }
            PENDING_MENU.with(|p| *p.borrow_mut() = Some((args, deferral)));
            show(m);
            Ok(())
        }));
        let mut token = Default::default();
        let _ = c11.add_ContextMenuRequested(&handler, &mut token);
    }
}

/// Answer the waiting right-click: run one of the engine's commands, or nothing.
pub fn finish_context_menu(command: Option<i32>) {
    let pending = PENDING_MENU.with(|p| p.borrow_mut().take());
    if let Some((args, deferral)) = pending {
        unsafe {
            if let Some(id) = command {
                let _ = args.SetSelectedCommandId(id);
            }
            let _ = deferral.Complete();
        }
    }
}

/// Mouse position on screen, in physical pixels.
pub fn cursor_pos() -> Option<(f32, f32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ok()? };
    Some((p.x as f32, p.y as f32))
}

/// Tell us when a tab starts or stops playing sound.
pub fn watch_audio(webview: &wry::WebView, on_change: impl Fn(bool) + 'static) {
    unsafe {
        let Ok(c8) = webview.webview().cast::<ICoreWebView2_8>() else { return };
        let handler = webview2_com::IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |sender, _| {
            if let Some(c8) = sender.and_then(|s| s.cast::<ICoreWebView2_8>().ok()) {
                let mut v = windows::core::BOOL(0);
                if c8.IsDocumentPlayingAudio(&mut v).is_ok() {
                    on_change(v.as_bool());
                }
            }
            Ok(())
        }));
        let mut token = Default::default();
        let _ = c8.add_IsDocumentPlayingAudioChanged(&handler, &mut token);
    }
}

/// The web engine's main process for this webview (its sound comes from it and its children).
pub fn browser_pid(webview: &wry::WebView) -> Option<u32> {
    let mut pid = 0u32;
    unsafe { webview.webview().BrowserProcessId(&mut pid).ok()? };
    (pid != 0).then_some(pid)
}

/// Refresh rate (Hz) of the monitor `hwnd` is on.
pub fn monitor_refresh(hwnd: isize) -> Option<u32> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST};
    unsafe {
        let mon = MonitorFromWindow(HWND(hwnd as _), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(mon, &mut info as *mut _ as *mut _).as_bool() {
            return None;
        }
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if !EnumDisplaySettingsW(windows::core::PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            return None;
        }
        (dm.dmDisplayFrequency > 1).then_some(dm.dmDisplayFrequency)
    }
}

/// Goat's own "can't reach this page" instead of the engine's Edge-branded one.
/// A failed load opens `goat://neterror?u=…&e=…`; going back past it skips the dead entry.
/// When a download last started (ms since the epoch). A navigation that turns into a download
/// ends "aborted"; that must not replace the page with a "can't reach" error.
static LAST_DOWNLOAD_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn epoch_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn note_download_started() {
    LAST_DOWNLOAD_MS.store(epoch_ms(), std::sync::atomic::Ordering::Relaxed);
}

pub fn watch_load_errors(webview: &wry::WebView) {
    use std::{cell::RefCell, rc::Rc};
    unsafe {
        let wv = webview.webview();
        if let Ok(s) = wv.Settings() {
            let _ = s.SetIsBuiltInErrorPageEnabled(false);
        }
        // (navigation id that was back/forward, last url that failed)
        let state: Rc<RefCell<(u64, String)>> = Rc::new(RefCell::new((u64::MAX, String::new())));
        {
            let state = state.clone();
            let h = webview2_com::NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                if let Ok(a3) = args.cast::<ICoreWebView2NavigationStartingEventArgs3>() {
                    let mut kind = COREWEBVIEW2_NAVIGATION_KIND::default();
                    let mut id = 0u64;
                    if a3.NavigationKind(&mut kind).is_ok() && args.NavigationId(&mut id).is_ok() {
                        let mut st = state.borrow_mut();
                        st.0 = if kind == COREWEBVIEW2_NAVIGATION_KIND_BACK_OR_FORWARD { id } else { u64::MAX };
                    }
                }
                Ok(())
            }));
            let mut token = Default::default();
            let _ = wv.add_NavigationStarting(&h, &mut token);
        }
        let h = webview2_com::NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
            let (Some(wv), Some(args)) = (sender, args) else { return Ok(()) };
            let mut ok = windows::core::BOOL::default();
            let _ = args.IsSuccess(&mut ok);
            if ok.as_bool() {
                return Ok(());
            }
            let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
            let _ = args.WebErrorStatus(&mut status);
            if status == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                return Ok(());
            }
            // "Aborted" is what a link that turns into a file download ends with (the timing
            // check alone missed it, e.g. while the Save As window was open): the page stays as
            // it was. Any other failure right after a download started is ignored too.
            if status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
                || epoch_ms().saturating_sub(LAST_DOWNLOAD_MS.load(std::sync::atomic::Ordering::Relaxed)) < 30_000
            {
                crate::crashlog::debug(format!("load error {} ignored (download or aborted)", status.0));
                return Ok(());
            }
            // The site answered (404, 500…): its own page shows.
            if let Ok(a2) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                let mut code = 0i32;
                if a2.HttpStatusCode(&mut code).is_ok() && code != 0 {
                    return Ok(());
                }
            }
            let mut p = PWSTR::null();
            let url = if wv.Source(&mut p).is_ok() { take_pwstr(p) } else { String::new() };
            if url.is_empty() || url.starts_with(crate::INTERNAL_BASE) || url.starts_with("about:") || url.starts_with("data:") {
                return Ok(());
            }
            let mut id = 0u64;
            let _ = args.NavigationId(&mut id);
            let back_into_dead = {
                let st = state.borrow();
                st.0 == id && st.1 == url
            };
            if back_into_dead {
                let mut can = windows::core::BOOL::default();
                if wv.CanGoBack(&mut can).is_ok() && can.as_bool() {
                    let _ = wv.GoBack();
                    return Ok(());
                }
            }
            state.borrow_mut().1 = url.clone();
            let target = format!("{}/neterror?e={}&u={}", crate::INTERNAL_BASE, status.0, urlencoding::encode(&url));
            let _ = wv.Navigate(&HSTRING::from(target));
            Ok(())
        }));
        let mut token = Default::default();
        let _ = wv.add_NavigationCompleted(&h, &mut token);
    }
}

/// Settings' cookie editor: list, save or delete cookies in this webview's profile.
/// `done` runs on the UI thread with the answer (a list for `List`, else `{"ok":true}`).
pub fn cookie_op(webview: &wry::WebView, op: crate::shared::CookieOp, done: impl FnOnce(Result<serde_json::Value, String>) + 'static) {
    use crate::shared::{CookieInfo, CookieOp};
    let mgr = unsafe { webview.webview().cast::<ICoreWebView2_2>().and_then(|w| w.CookieManager()) };
    let Ok(mgr) = mgr else {
        done(Err("The cookie store isn't available.".into()));
        return;
    };
    let read = |c: &ICoreWebView2Cookie| unsafe {
        let s = |f: &dyn Fn(*mut PWSTR) -> windows::core::Result<()>| {
            let mut p = PWSTR::null();
            if f(&mut p).is_ok() { take_pwstr(p) } else { String::new() }
        };
        let b = |f: &dyn Fn(*mut windows::core::BOOL) -> windows::core::Result<()>| {
            let mut v = windows::core::BOOL::default();
            f(&mut v).is_ok() && v.as_bool()
        };
        let mut expires = 0f64;
        let _ = c.Expires(&mut expires);
        let mut ss = COREWEBVIEW2_COOKIE_SAME_SITE_KIND::default();
        let _ = c.SameSite(&mut ss);
        CookieInfo {
            name: s(&|p| c.Name(p)),
            value: s(&|p| c.Value(p)),
            domain: s(&|p| c.Domain(p)),
            path: s(&|p| c.Path(p)),
            expires,
            session: b(&|p| c.IsSession(p)),
            secure: b(&|p| c.IsSecure(p)),
            http_only: b(&|p| c.IsHttpOnly(p)),
            same_site: match ss {
                COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT => "strict",
                COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE => "none",
                _ => "lax",
            }
            .into(),
        }
    };
    let handle = |m: &ICoreWebView2CookieManager, c: &CookieInfo| unsafe { m.CreateCookie(&HSTRING::from(c.name.as_str()), &HSTRING::from(c.value.as_str()), &HSTRING::from(c.domain.as_str()), &HSTRING::from(c.path.as_str())) };
    let ok = || Ok(serde_json::json!({ "ok": true }));
    match op {
        CookieOp::List | CookieOp::DeleteSite { .. } => {
            let site = match &op {
                CookieOp::DeleteSite { domain } => Some(domain.trim_start_matches('.').to_lowercase()),
                _ => None,
            };
            let m2 = mgr.clone();
            let mut done = Some(done);
            let h = webview2_com::GetCookiesCompletedHandler::create(Box::new(move |hr, list| {
                let Some(done) = done.take() else { return Ok(()) };
                let Some(list) = list.filter(|_| hr.is_ok()) else {
                    done(Err("Couldn't read cookies.".into()));
                    return Ok(());
                };
                let mut n = 0u32;
                let _ = unsafe { list.Count(&mut n) };
                let mut out = Vec::new();
                for i in 0..n {
                    let Ok(c) = (unsafe { list.GetValueAtIndex(i) }) else { continue };
                    let info = read(&c);
                    match &site {
                        Some(d) => {
                            if info.domain.trim_start_matches('.').eq_ignore_ascii_case(d) {
                                let _ = unsafe { m2.DeleteCookie(&c) };
                            }
                        }
                        None => out.push(info),
                    }
                }
                done(if site.is_some() { Ok(serde_json::json!({ "ok": true })) } else { Ok(serde_json::to_value(out).unwrap_or_default()) });
                Ok(())
            }));
            if unsafe { mgr.GetCookies(windows::core::PCWSTR::null(), &h) }.is_err() {
                // `done` was moved into the handler; it reports nothing if the call itself failed.
                crate::crashlog::debug("cookie editor: GetCookies failed");
            }
        }
        CookieOp::Set { cookie, original } => {
            let c = &cookie;
            if c.name.trim().is_empty() || c.domain.trim().is_empty() {
                done(Err("A cookie needs a name and a site.".into()));
                return;
            }
            if let Some(o) = &original {
                if o.name != c.name || o.domain != c.domain || o.path != c.path {
                    if let Ok(old) = handle(&mgr, o) {
                        let _ = unsafe { mgr.DeleteCookie(&old) };
                    }
                }
            }
            let path = if c.path.is_empty() { "/".to_string() } else { c.path.clone() };
            let c = CookieInfo { path, ..c.clone() };
            let r = unsafe {
                handle(&mgr, &c).and_then(|ck| {
                    if !c.session && c.expires > 0.0 {
                        ck.SetExpires(c.expires)?;
                    }
                    ck.SetIsSecure(c.secure || c.same_site == "none")?;
                    ck.SetIsHttpOnly(c.http_only)?;
                    ck.SetSameSite(match c.same_site.as_str() {
                        "strict" => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
                        "none" => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE,
                        _ => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
                    })?;
                    mgr.AddOrUpdateCookie(&ck)
                })
            };
            done(r.map(|_| serde_json::json!({ "ok": true })).map_err(|e| format!("Couldn't save the cookie: {}", e.message())));
        }
        CookieOp::Delete { cookie } => {
            let r = handle(&mgr, &cookie).and_then(|c| unsafe { mgr.DeleteCookie(&c) });
            done(r.map(|_| serde_json::json!({ "ok": true })).map_err(|e| format!("Couldn't delete the cookie: {}", e.message())));
        }
        CookieOp::DeleteAll => {
            let r = unsafe { mgr.DeleteAllCookies() };
            done(r.map_err(|e| e.message().to_string()).and_then(|_| ok()));
        }
    }
}

/// Turn loaded extensions on or off by WebView2 id (the setting is kept in the profile too).
pub fn set_extensions_enabled(webview: &wry::WebView, wanted: Vec<(String, bool)>) {
    unsafe {
        let Ok(c13) = webview.webview().cast::<ICoreWebView2_13>() else { return };
        let Ok(profile) = c13.Profile() else { return };
        let Ok(p7) = profile.cast::<ICoreWebView2Profile7>() else { return };
        let handler = webview2_com::ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |_hr, list| {
            let Some(list) = list else { return Ok(()) };
            let mut n = 0u32;
            let _ = list.Count(&mut n);
            for i in 0..n {
                let Ok(ext) = list.GetValueAtIndex(i) else { continue };
                let mut id = PWSTR::null();
                if ext.Id(&mut id).is_err() {
                    continue;
                }
                let id = take_pwstr(id);
                let Some((_, on)) = wanted.iter().find(|(w, _)| *w == id) else { continue };
                let mut cur = windows::core::BOOL::default();
                if ext.IsEnabled(&mut cur).is_ok() && cur.as_bool() == *on {
                    continue;
                }
                let (on, id2) = (*on, id.clone());
                let done = webview2_com::BrowserExtensionEnableCompletedHandler::create(Box::new(move |hr| {
                    crate::crashlog::debug(format!("extension {id2} {}: {hr:?}", if on { "on" } else { "off" }));
                    Ok(())
                }));
                let _ = ext.Enable(on, &done);
            }
            Ok(())
        }));
        let _ = p7.GetBrowserExtensions(&handler);
    }
}

/// The page's icon as PNG bytes, each time it changes.
pub fn watch_favicon(webview: &wry::WebView, on_png: impl Fn(Vec<u8>) + Clone + 'static) {
    unsafe {
        let Ok(c15) = webview.webview().cast::<ICoreWebView2_15>() else { return };
        let handler = webview2_com::FaviconChangedEventHandler::create(Box::new(move |sender, _| {
            let Some(wv) = sender else { return Ok(()) };
            let Ok(c15) = wv.cast::<ICoreWebView2_15>() else { return Ok(()) };
            let cb = on_png.clone();
            let done = webview2_com::GetFaviconCompletedHandler::create(Box::new(move |hr, stream| {
                let Some(stream) = stream.filter(|_| hr.is_ok()) else { return Ok(()) };
                let mut out = Vec::new();
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let mut n = 0u32;
                    let r = stream.Read(buf.as_mut_ptr() as *mut _, buf.len() as u32, Some(&mut n));
                    if r.is_err() || n == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..n as usize]);
                    if out.len() > 2 << 20 {
                        return Ok(());
                    }
                }
                if !out.is_empty() {
                    cb(out);
                }
                Ok(())
            }));
            let _ = c15.GetFavicon(COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, &done);
            Ok(())
        }));
        let mut token = Default::default();
        let _ = c15.add_FaviconChanged(&handler, &mut token);
    }
}

/// Show a (hidden) top-level window of this process by its title at (x, y, w, h) physical
/// pixels and bring it to the front. Works from any thread.
pub fn show_window_by_title(title: &str, r: [f32; 4]) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, SetWindowPos, ShowWindow, HWND_TOP, SWP_SHOWWINDOW, SW_SHOW};
    unsafe {
        match FindWindowW(None, &HSTRING::from(title)) {
            Ok(h) if !h.is_invalid() => {
                // Back on the taskbar like any Goat window.
                use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                SetWindowLongPtrW(h, GWL_EXSTYLE, (ex & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW.0 as isize);
                let _ = SetWindowPos(h, Some(HWND_TOP), r[0] as i32, r[1] as i32, r[2] as i32, r[3] as i32, SWP_SHOWWINDOW);
                let _ = ShowWindow(h, SW_SHOW);
                let _ = SetForegroundWindow(h);
                true
            }
            _ => false,
        }
    }
}

/// Hide a top-level window of this process by its title (the standby window).
pub fn hide_window_by_title(title: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsWindowVisible, ShowWindow, SW_HIDE};
    unsafe {
        if let Ok(h) = FindWindowW(None, &HSTRING::from(title)) {
            if !h.is_invalid() && IsWindowVisible(h).as_bool() {
                let _ = ShowWindow(h, SW_HIDE);
            }
        }
    }
}

/// Windows' own Save As window for a download. None when cancelled.
pub fn save_as_dialog(suggested: &std::path::Path) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{FileSaveDialog, IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, SIGDN_FILESYSPATH};
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe {
        let dlg: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().unwrap_or_default();
        let _ = dlg.SetOptions(opts | FOS_OVERWRITEPROMPT | FOS_FORCEFILESYSTEM);
        if let Some(name) = suggested.file_name() {
            let _ = dlg.SetFileName(&HSTRING::from(name.to_string_lossy().as_ref()));
        }
        if let Some(ext) = suggested.extension() {
            let _ = dlg.SetDefaultExtension(&HSTRING::from(ext.to_string_lossy().as_ref()));
        }
        // Downloads the first time; after that Windows remembers the last folder used.
        if let Some(dir) = suggested.parent() {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dir.as_os_str()), None) {
                let _ = dlg.SetDefaultFolder(&item);
            }
        }
        dlg.Show(Some(GetForegroundWindow())).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(std::path::PathBuf::from)
    }
}

/// The main window is created with a transparent surface (pop-ups need that surface format), and
/// the window system then composes it as a see-through window, which makes dragging it jitter.
/// Goat paints every pixel itself, so turn the see-through blending off for this window.
pub fn make_opaque(frame: &eframe::Frame) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DwmEnableBlurBehindWindow, DWM_BB_ENABLE, DWM_BLURBEHIND};
    use windows::Win32::Graphics::Gdi::HRGN;
    let Ok(h) = frame.window_handle() else { return };
    let RawWindowHandle::Win32(w) = h.as_raw() else { return };
    unsafe {
        let bb = DWM_BLURBEHIND { dwFlags: DWM_BB_ENABLE, fEnable: false.into(), hRgnBlur: HRGN::default(), fTransitionOnMaximized: false.into() };
        let _ = DwmEnableBlurBehindWindow(HWND(w.hwnd.get() as _), &bb);
    }
}

/// True while Windows is running its own window move/resize loop (the title bar drag).
pub fn in_move_size() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO, GUI_INMOVESIZE};
    unsafe {
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(0, &mut info).is_ok() && (info.flags & GUI_INMOVESIZE).0 != 0
    }
}

/// Goat isn't a game: with variable refresh rate the monitor followed Goat's own (uneven)
/// redraws, so web pages stuttered. Windows' per-app graphics setting turns that off for Goat
/// (the same switch as Settings > Display > Graphics > Goat). Only written if not already set.
pub fn opt_out_of_vrr() {
    use windows::Win32::System::Registry::{RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, RegCloseKey, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ};
    let Ok(exe) = std::env::current_exe() else { return };
    let name = HSTRING::from(exe.as_os_str());
    unsafe {
        let mut key = HKEY::default();
        if RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from("Software\\Microsoft\\DirectX\\UserGpuPreferences"), None, None, REG_OPTION_NON_VOLATILE, KEY_READ | KEY_WRITE, None, &mut key, None).is_err() {
            return;
        }
        // Keep anything the user chose there (e.g. which GPU); only add the VRR switch.
        let mut buf = vec![0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        let cur = if RegQueryValueExW(key, &name, None, None, Some(buf.as_mut_ptr() as *mut u8), Some(&mut len)).is_ok() {
            String::from_utf16_lossy(&buf[..(len as usize / 2)]).trim_end_matches('\0').to_string()
        } else {
            String::new()
        };
        if !cur.contains("VRROptimizeEnable=") {
            let new = format!("{cur}VRROptimizeEnable=0;");
            let w: Vec<u16> = new.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
            let _ = RegSetValueExW(key, &name, None, REG_SZ, Some(bytes));
            crate::crashlog::debug("variable refresh rate turned off for Goat (Windows graphics setting)");
        }
        let _ = RegCloseKey(key);
    }
}

use crate::DlEvent;

thread_local! {
    /// Running downloads, so the bar's buttons can cancel / pause / resume them.
    static DL_OPS: std::cell::RefCell<std::collections::HashMap<u64, ICoreWebView2DownloadOperation>> = Default::default();
}
static NEXT_DL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Follow each download's progress (WebView2 only tells about progress to whoever asks).
/// Runs after wry's own handler, so the Save As choice (or a cancel) is already made.
pub fn watch_downloads(webview: &wry::WebView, on: impl Fn(DlEvent) + Clone + 'static) {
    unsafe {
        let Ok(c4) = webview.webview().cast::<ICoreWebView2_4>() else { return };
        let h = webview2_com::DownloadStartingEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut cancel = windows::core::BOOL::default();
            let _ = args.Cancel(&mut cancel);
            if cancel.as_bool() {
                return Ok(());
            }
            let Ok(op) = args.DownloadOperation() else { return Ok(()) };
            let id = NEXT_DL.fetch_add(1, Ordering::Relaxed);
            let mut p = PWSTR::null();
            let path = if args.ResultFilePath(&mut p).is_ok() { take_pwstr(p) } else { String::new() };
            let mut total = 0i64;
            let _ = op.TotalBytesToReceive(&mut total);
            on(DlEvent::Start { id, path, total });
            DL_OPS.with(|m| m.borrow_mut().insert(id, op.clone()));
            // Progress, at most ~8 times a second.
            let last = std::rc::Rc::new(std::cell::Cell::new(std::time::Instant::now() - std::time::Duration::from_secs(1)));
            let cb = on.clone();
            let ph = webview2_com::BytesReceivedChangedEventHandler::create(Box::new(move |op, _| {
                let Some(op) = op else { return Ok(()) };
                if last.get().elapsed() < std::time::Duration::from_millis(120) {
                    return Ok(());
                }
                last.set(std::time::Instant::now());
                let (mut received, mut total) = (0i64, 0i64);
                let _ = op.BytesReceived(&mut received);
                let _ = op.TotalBytesToReceive(&mut total);
                cb(DlEvent::Progress { id, received, total });
                Ok(())
            }));
            let mut t = Default::default();
            let _ = op.add_BytesReceivedChanged(&ph, &mut t);
            let cb = on.clone();
            let sh = webview2_com::StateChangedEventHandler::create(Box::new(move |op, _| {
                let Some(op) = op else { return Ok(()) };
                let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
                let _ = op.State(&mut st);
                let mut p = PWSTR::null();
                let path = if op.ResultFilePath(&mut p).is_ok() { take_pwstr(p) } else { String::new() };
                let state = if st == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                    crate::DlState::Done
                } else if st == COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED {
                    let mut why = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                    let _ = op.InterruptReason(&mut why);
                    let mut can = windows::core::BOOL::default();
                    let _ = op.CanResume(&mut can);
                    if why == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                        crate::DlState::Cancelled
                    } else if why == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED {
                        crate::DlState::Paused
                    } else {
                        crate::DlState::Failed { reason: interrupt_text(why.0), can_resume: can.as_bool() }
                    }
                } else {
                    let (mut received, mut total) = (0i64, 0i64);
                    let _ = op.BytesReceived(&mut received);
                    let _ = op.TotalBytesToReceive(&mut total);
                    cb(DlEvent::Progress { id, received, total });
                    crate::DlState::Running
                };
                if matches!(state, crate::DlState::Done | crate::DlState::Cancelled) {
                    DL_OPS.with(|m| m.borrow_mut().remove(&id));
                }
                crate::crashlog::debug(format!("download {id}: {state:?}"));
                cb(DlEvent::State { id, state, path });
                Ok(())
            }));
            let mut t = Default::default();
            let _ = op.add_StateChanged(&sh, &mut t);
            Ok(())
        }));
        let mut token = Default::default();
        let _ = c4.add_DownloadStarting(&h, &mut token);
    }
}

fn interrupt_text(code: i32) -> String {
    match code {
        1 | 7 => "Couldn't save the file",
        2 => "Not allowed to save there",
        3 => "Disk full",
        4 => "File name too long",
        5 => "File too large",
        6 => "Blocked as dangerous",
        8 | 9 => "Blocked by Windows security",
        10 | 11 | 24 => "The file came through incomplete",
        12 | 14 => "Connection lost",
        13 => "The connection timed out",
        15 => "The server is down",
        16 | 17 | 19 | 23 | 25 => "The server had a problem",
        18 => "The server can't resume this download",
        20 | 22 => "The server refused the download",
        21 => "The site's certificate is invalid",
        27 => "Goat closed before it finished",
        29 => "Downloading crashed",
        _ => "Download failed",
    }
    .to_string()
}

/// The bar's buttons.
pub fn download_action(id: u64, what: &str) -> bool {
    DL_OPS.with(|m| {
        let m = m.borrow();
        let Some(op) = m.get(&id) else { return false };
        unsafe {
            match what {
                "cancel" => op.Cancel().is_ok(),
                "pause" => op.Pause().is_ok(),
                "resume" => op.Resume().is_ok(),
                _ => false,
            }
        }
    })
}

// ------------------------------------------------------------------ site permissions

/// A site asking for a permission it has no saved choice for. Goat shows its own prompt and
/// answers with `perm_answer(id, …)`.
use crate::PermAsk;

thread_local! {
    static PERM_PENDING: std::cell::RefCell<std::collections::HashMap<u64, (ICoreWebView2PermissionRequestedEventArgs, ICoreWebView2Deferral)>> = Default::default();
}
static NEXT_PERM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn perm_kind_name(k: i32) -> Option<&'static str> {
    Some(match k {
        1 => "microphone",
        2 => "camera",
        3 => "location",
        4 => "notifications",
        5 => "sensors",
        6 => "clipboard",
        7 => "downloads",
        8 => "files",
        9 => "autoplay",
        10 => "fonts",
        11 => "midi",
        12 => "windows",
        _ => return None,
    })
}

fn perm_kind_code(name: &str) -> Option<i32> {
    (1..=12).find(|k| perm_kind_name(*k) == Some(name))
}

/// Handle every permission request in this tab: a saved choice (or default) answers at once;
/// otherwise `ask` is told and the request waits for `perm_answer`. WebView2's own prompt and
/// its own memory of choices are not used: Goat's settings are the one place choices live.
pub fn watch_permissions(
    webview: &wry::WebView,
    decide: impl Fn(&str, &'static str) -> Option<bool> + 'static,
    ask: impl Fn(PermAsk) + 'static,
) {
    unsafe {
        let h = webview2_com::PermissionRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
            let _ = args.PermissionKind(&mut kind);
            let Some(name) = perm_kind_name(kind.0) else { return Ok(()) };
            let mut p = PWSTR::null();
            let uri = if args.Uri(&mut p).is_ok() { take_pwstr(p) } else { String::new() };
            let origin = crate::store::perm_origin(&uri);
            if let Ok(a3) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                let _ = a3.SetSavesInProfile(false);
            }
            if let Ok(a2) = args.cast::<ICoreWebView2PermissionRequestedEventArgs2>() {
                let _ = a2.SetHandled(true);
            }
            match decide(&origin, name) {
                Some(allow) => {
                    let _ = args.SetState(if allow { COREWEBVIEW2_PERMISSION_STATE_ALLOW } else { COREWEBVIEW2_PERMISSION_STATE_DENY });
                }
                None => {
                    let Ok(def) = args.GetDeferral() else {
                        let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
                        return Ok(());
                    };
                    let id = NEXT_PERM.fetch_add(1, Ordering::Relaxed);
                    PERM_PENDING.with(|m| m.borrow_mut().insert(id, (args.clone(), def)));
                    crate::crashlog::debug(format!("permission asked: {origin} {name}"));
                    ask(PermAsk { id, origin, kind: name });
                }
            }
            Ok(())
        }));
        let mut token = Default::default();
        let _ = webview.webview().add_PermissionRequested(&h, &mut token);
    }
}

/// Answer a waiting request: Some(true) allow, Some(false)/None block (None = just this once).
pub fn perm_answer(id: u64, allow: bool) {
    if let Some((args, def)) = PERM_PENDING.with(|m| m.borrow_mut().remove(&id)) {
        unsafe {
            let _ = args.SetState(if allow { COREWEBVIEW2_PERMISSION_STATE_ALLOW } else { COREWEBVIEW2_PERMISSION_STATE_DENY });
            let _ = def.Complete();
        }
    }
}

/// Tell the web engine about a changed choice, so a site checking its permissions (without
/// asking) sees the new answer. None = back to "ask".
pub fn perm_sync(webview: &wry::WebView, origin: &str, kind: &str, allow: Option<bool>) {
    let Some(code) = perm_kind_code(kind) else { return };
    unsafe {
        let Ok(c13) = webview.webview().cast::<ICoreWebView2_13>() else { return };
        let Ok(profile) = c13.Profile() else { return };
        let Ok(p4) = profile.cast::<ICoreWebView2Profile4>() else { return };
        let state = match allow {
            Some(true) => COREWEBVIEW2_PERMISSION_STATE_ALLOW,
            Some(false) => COREWEBVIEW2_PERMISSION_STATE_DENY,
            None => COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
        };
        let done = webview2_com::SetPermissionStateCompletedHandler::create(Box::new(|_| Ok(())));
        let _ = p4.SetPermissionState(COREWEBVIEW2_PERMISSION_KIND(code), &HSTRING::from(origin), state, &done);
    }
}

/// Windows' own Open window: a folder (`folder`) or a .crx/.zip extension package. Runs on any
/// thread (sets COM up for itself). None when cancelled.
pub fn pick_extension(folder: bool) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().unwrap_or_default();
        let _ = dlg.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | if folder { FOS_PICKFOLDERS } else { Default::default() });
        if folder {
            let _ = dlg.SetTitle(&HSTRING::from("Choose the extension's folder (the one with manifest.json)"));
        } else {
            let _ = dlg.SetTitle(&HSTRING::from("Choose an extension package"));
            let name = HSTRING::from("Extension packages (*.crx, *.zip)");
            let spec = HSTRING::from("*.crx;*.zip");
            let f = [COMDLG_FILTERSPEC { pszName: windows::core::PCWSTR(name.as_ptr()), pszSpec: windows::core::PCWSTR(spec.as_ptr()) }];
            let _ = dlg.SetFileTypes(&f);
        }
        dlg.Show(Some(GetForegroundWindow())).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(std::path::PathBuf::from)
    }
}
