//! Safe Rust bindings to the embedded QuickJS-NG C11 + micro-DOM sandbox.

use std::fmt;

/// Response returned by the host fetch callback for subrequests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsSubResponse {
    pub status: u16,
    pub content_type: String,
    pub url: String,
    pub body: Vec<u8>,
}

/// Outcome of a host fetch callback invoked by scripts or module loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsFetchOutcome {
    Ok(JsSubResponse),
    Skipped,
    Error(String),
}

/// Resource limits and execution options for [`run_js_sandbox`].
#[derive(Debug, Clone)]
pub struct JsRunOpts {
    pub memory_limit: usize,
    pub stack_limit: usize,
    pub timeout_ms: u32,
    pub max_subrequests: u32,
    pub max_virtual_ms: u32,
    pub user_agent: String,
    pub cross_origin_scripts: bool,
}

impl Default for JsRunOpts {
    fn default() -> Self {
        Self {
            memory_limit: 64 << 20,
            stack_limit: 1 << 20,
            timeout_ms: 500,
            max_subrequests: 8,
            max_virtual_ms: 60_000,
            user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
            cross_origin_scripts: false,
        }
    }
}

/// Rendered DOM output and execution telemetry from the JS sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsRunResult {
    pub html: String,
    pub nodes_added: usize,
    pub text_added: usize,
    pub scripts_executed: u32,
    pub scripts_skipped: u32,
    pub exceptions: u32,
    pub has_fatal_exception: bool,
    pub subrequests: u32,
    pub subrequests_failed: u32,
    pub virtual_ms: u32,
    pub navigation: Option<String>,
    pub cookies: Vec<String>,
    pub first_error: Option<String>,
}

impl JsRunResult {
    /// Returns whether scripts added visible text nodes to the document body.
    #[inline]
    pub fn rendered(&self) -> bool {
        self.nodes_added > 0
    }
}

/// Structured error kinds produced by the JS sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsSandboxError {
    Unavailable,
    Timeout,
    OutOfMemory,
    Init(String),
}

impl fmt::Display for JsSandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => write!(
                f,
                "JS sandbox is not compiled in (enable feature `js-sandbox`)"
            ),
            Self::Timeout => write!(f, "JS sandbox execution timed out"),
            Self::OutOfMemory => write!(f, "JS sandbox exceeded memory limit"),
            Self::Init(msg) => write!(f, "JS sandbox initialization failed: {msg}"),
        }
    }
}

impl std::error::Error for JsSandboxError {}

/// Reports whether the QuickJS-NG sandbox was compiled into this binary.
#[inline]
pub fn js_sandbox_available() -> bool {
    cfg!(rc_has_js_sandbox)
}

#[cfg(rc_has_js_sandbox)]
mod ffi {
    use std::ffi::c_void;

    pub(crate) const RC_JS_FETCH_OK: i32 = 0;
    pub(crate) const RC_JS_FETCH_SKIPPED: i32 = 1;
    pub(crate) const RC_JS_FETCH_ERROR: i32 = 2;

    pub(crate) const RC_JS_ERR_TIMEOUT: i32 = 1;
    pub(crate) const RC_JS_ERR_OOM: i32 = 2;

    #[repr(C)]
    pub(crate) struct RcJsFetchResp {
        pub kind: i32,
        pub http_status: u16,
        pub content_type: *const u8,
        pub content_type_len: usize,
        pub final_url: *const u8,
        pub final_url_len: usize,
        pub body: *const u8,
        pub body_len: usize,
        pub free_fn: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
        pub payload: *mut c_void,
    }

    pub(crate) type RcJsFetchFn = unsafe extern "C" fn(
        user_ctx: *mut c_void,
        method: *const u8,
        method_len: usize,
        url: *const u8,
        url_len: usize,
        body: *const u8,
        body_len: usize,
        out_resp: *mut RcJsFetchResp,
    ) -> i32;

    #[repr(C)]
    pub(crate) struct RcJsRunOpts {
        pub memory_limit: usize,
        pub stack_limit: usize,
        pub timeout_ms: u32,
        pub max_subrequests: u32,
        pub max_virtual_ms: u32,
        pub user_agent: *const u8,
        pub user_agent_len: usize,
        pub cross_origin_scripts: i32,
        pub fetch_fn: Option<RcJsFetchFn>,
        pub fetch_ctx: *mut c_void,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(crate) struct RcJsRunResult {
        pub status: i32,
        pub html: *mut u8,
        pub html_len: usize,
        pub nodes_added: usize,
        pub text_added: usize,
        pub scripts_executed: u32,
        pub scripts_skipped: u32,
        pub exceptions: u32,
        pub has_fatal_exception: u8,
        pub subrequests: u32,
        pub subrequests_failed: u32,
        pub virtual_ms: u32,
        pub navigation_url: *mut u8,
        pub navigation_url_len: usize,
        pub cookies_written: *mut u8,
        pub cookies_written_len: usize,
        pub first_error: *mut u8,
        pub first_error_len: usize,
    }

    pub(crate) struct ResultGuard(pub RcJsRunResult);

    impl Drop for ResultGuard {
        fn drop(&mut self) {
            // SAFETY: `rc_js_sandbox_result_free` handles NULL and zeroed fields safely.
            unsafe { rc_js_sandbox_result_free(&mut self.0) };
        }
    }

    pub(crate) unsafe fn bytes_to_string(ptr: *const u8, len: usize) -> String {
        if ptr.is_null() || len == 0 {
            return String::new();
        }
        // SAFETY: `ptr` is valid for `len` initialized bytes until `ResultGuard` drops.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf8_lossy(slice).into_owned()
    }

    unsafe extern "C" {
        pub(crate) fn rc_js_sandbox_run(
            html: *const u8,
            html_len: usize,
            base_url: *const u8,
            base_url_len: usize,
            opts: *const RcJsRunOpts,
            out: *mut RcJsRunResult,
        ) -> i32;
        pub(crate) fn rc_js_sandbox_result_free(res: *mut RcJsRunResult);
    }
}

/// Executes inline and external scripts in `html` inside a bounded QuickJS-NG sandbox.
pub fn run_js_sandbox<F>(
    html: &str,
    base_url: &str,
    opts: &JsRunOpts,
    mut fetch_cb: F,
) -> Result<JsRunResult, String>
where
    F: FnMut(&str, &str, Option<&[u8]>) -> JsFetchOutcome,
{
    #[cfg(rc_has_js_sandbox)]
    {
        use std::ffi::c_void;

        unsafe extern "C" fn free_payload(_ctx: *mut c_void, payload: *mut c_void) {
            if !payload.is_null() {
                // SAFETY: `payload` was allocated via `Box::into_raw` in `fetch_trampoline`.
                unsafe { drop(Box::from_raw(payload as *mut JsSubResponse)) };
            }
        }

        unsafe extern "C" fn fetch_trampoline<F>(
            user_ctx: *mut c_void,
            method: *const u8,
            method_len: usize,
            url: *const u8,
            url_len: usize,
            body: *const u8,
            body_len: usize,
            out_resp: *mut ffi::RcJsFetchResp,
        ) -> i32
        where
            F: FnMut(&str, &str, Option<&[u8]>) -> JsFetchOutcome,
        {
            // SAFETY: Caller supplies valid UTF-8 C buffers and a live `F` pointer.
            let cb = unsafe { &mut *(user_ctx as *mut F) };
            let m_bytes = if method.is_null() || method_len == 0 {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(method, method_len) }
            };
            let u_bytes = if url.is_null() || url_len == 0 {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(url, url_len) }
            };
            let b_opt = if body.is_null() || body_len == 0 {
                None
            } else {
                Some(unsafe { std::slice::from_raw_parts(body, body_len) })
            };
            let m_str = std::str::from_utf8(m_bytes).unwrap_or("GET");
            let u_str = std::str::from_utf8(u_bytes).unwrap_or("");

            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(m_str, u_str, b_opt)));
            let out = unsafe { &mut *out_resp };
            match outcome {
                Ok(JsFetchOutcome::Ok(resp)) => {
                    let boxed = Box::new(resp);
                    out.kind = ffi::RC_JS_FETCH_OK;
                    out.http_status = boxed.status;
                    out.content_type = boxed.content_type.as_ptr();
                    out.content_type_len = boxed.content_type.len();
                    out.final_url = boxed.url.as_ptr();
                    out.final_url_len = boxed.url.len();
                    out.body = boxed.body.as_ptr();
                    out.body_len = boxed.body.len();
                    out.free_fn = Some(free_payload);
                    out.payload = Box::into_raw(boxed) as *mut c_void;
                    0
                }
                Ok(JsFetchOutcome::Skipped) => {
                    out.kind = ffi::RC_JS_FETCH_SKIPPED;
                    0
                }
                Ok(JsFetchOutcome::Error(_)) | Err(_) => {
                    out.kind = ffi::RC_JS_FETCH_ERROR;
                    -1
                }
            }
        }

        let c_opts = ffi::RcJsRunOpts {
            memory_limit: opts.memory_limit,
            stack_limit: opts.stack_limit,
            timeout_ms: opts.timeout_ms,
            max_subrequests: opts.max_subrequests,
            max_virtual_ms: opts.max_virtual_ms,
            user_agent: opts.user_agent.as_ptr(),
            user_agent_len: opts.user_agent.len(),
            cross_origin_scripts: i32::from(opts.cross_origin_scripts),
            fetch_fn: Some(fetch_trampoline::<F>),
            fetch_ctx: (&mut fetch_cb as *mut F).cast::<c_void>(),
        };

        let mut guard = ffi::ResultGuard(ffi::RcJsRunResult::default());
        // SAFETY: Slices and `c_opts` outlive `rc_js_sandbox_run`; `guard` frees C buffers.
        let rc = unsafe {
            ffi::rc_js_sandbox_run(
                html.as_ptr(),
                html.len(),
                base_url.as_ptr(),
                base_url.len(),
                &c_opts,
                &mut guard.0,
            )
        };
        let r = &guard.0;
        if rc != 0 {
            let err = match r.status {
                ffi::RC_JS_ERR_TIMEOUT => JsSandboxError::Timeout,
                ffi::RC_JS_ERR_OOM => JsSandboxError::OutOfMemory,
                _ => JsSandboxError::Init(format!("status code {}", r.status)),
            };
            return Err(err.to_string());
        }

        // SAFETY: All non-null pointers in `r` remain valid until `guard` drops.
        unsafe {
            let cookies_raw = ffi::bytes_to_string(r.cookies_written, r.cookies_written_len);
            let cookies = if cookies_raw.is_empty() {
                Vec::new()
            } else {
                cookies_raw.lines().map(str::to_string).collect()
            };
            let navigation = if r.navigation_url.is_null() || r.navigation_url_len == 0 {
                None
            } else {
                Some(ffi::bytes_to_string(r.navigation_url, r.navigation_url_len))
            };
            let first_error = if r.first_error.is_null() {
                None
            } else {
                Some(ffi::bytes_to_string(r.first_error, r.first_error_len))
            };

            Ok(JsRunResult {
                html: ffi::bytes_to_string(r.html, r.html_len),
                nodes_added: r.nodes_added,
                text_added: r.text_added,
                scripts_executed: r.scripts_executed,
                scripts_skipped: r.scripts_skipped,
                exceptions: r.exceptions,
                has_fatal_exception: r.has_fatal_exception != 0,
                subrequests: r.subrequests,
                subrequests_failed: r.subrequests_failed,
                virtual_ms: r.virtual_ms,
                navigation,
                cookies,
                first_error,
            })
        }
    }
    #[cfg(not(rc_has_js_sandbox))]
    {
        let _ = (html, base_url, opts, &mut fetch_cb);
        Err(JsSandboxError::Unavailable.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(rc_has_js_sandbox)]
    use std::time::Instant;

    #[test]
    fn availability_matches_feature_cfg() {
        assert_eq!(js_sandbox_available(), cfg!(rc_has_js_sandbox));
        if !js_sandbox_available() {
            let err = run_js_sandbox(
                "<body></body>",
                "https://example.com/",
                &JsRunOpts::default(),
                |_, _, _| JsFetchOutcome::Skipped,
            )
            .unwrap_err();
            assert!(err.contains("not compiled in"), "unexpected error: {err}");
        }
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn inline_script_mutates_dom_and_counts_added() {
        let html = r#"<!doctype html><html><body><div id="app"></div><script>
            document.getElementById('app').innerHTML = '<h1>Rendered</h1><p>Body text</p>';
        </script></body></html>"#;

        let res = run_js_sandbox(
            html,
            "https://example.com/",
            &JsRunOpts::default(),
            |_, _, _| JsFetchOutcome::Skipped,
        )
        .expect("inline script should succeed");

        assert!(res.html.contains("<h1>Rendered</h1><p>Body text</p>"));
        assert!(res.nodes_added > 0, "expected nodes_added > 0");
        assert!(res.text_added > 0, "expected text_added > 0");
        assert!(res.rendered());
        assert_eq!(res.scripts_executed, 1);
        assert_eq!(res.exceptions, 0);
        assert!(!res.has_fatal_exception);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn async_fetch_and_virtual_timer_complete_instantly() {
        let html = r#"<!doctype html><html><body><div id="out">Loading</div><script>
            fetch('/api/data')
              .then(r => r.json())
              .then(data => {
                setTimeout(() => {
                  document.getElementById('out').textContent = data.message + ' @' + data.count;
                }, 1000);
              });
        </script></body></html>"#;

        let t0 = Instant::now();
        let res = run_js_sandbox(
            html,
            "https://site.test/app",
            &JsRunOpts::default(),
            |method, url, _| {
                assert_eq!(method, "GET");
                assert_eq!(url, "https://site.test/api/data");
                JsFetchOutcome::Ok(JsSubResponse {
                    status: 200,
                    content_type: "application/json".to_string(),
                    url: url.to_string(),
                    body: br#"{"message":"Fetched","count":42}"#.to_vec(),
                })
            },
        )
        .expect("async fetch + timer should succeed");
        let elapsed = t0.elapsed();

        assert!(
            elapsed.as_millis() < 50,
            "virtual clock took too long: {elapsed:?}"
        );
        assert!(
            res.html.contains(r#"<div id="out">Fetched @42</div>"#),
            "{}",
            res.html
        );
        assert_eq!(res.subrequests, 1);
        assert_eq!(res.subrequests_failed, 0);
        assert_eq!(res.virtual_ms, 1000);
        assert!(res.nodes_added > 0);
        assert!(res.text_added > 0);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn cookie_assignment_and_reload_capture_both() {
        let html = r#"<!doctype html><html><body><script>
            document.cookie = 'clearance=abc; path=/';
            location.reload();
        </script></body></html>"#;

        let res = run_js_sandbox(
            html,
            "https://challenge.test/page",
            &JsRunOpts::default(),
            |_, _, _| JsFetchOutcome::Skipped,
        )
        .expect("cookie reload should succeed");

        assert_eq!(res.cookies, vec!["clearance=abc; path=/"]);
        assert_eq!(
            res.navigation.as_deref(),
            Some("https://challenge.test/page")
        );
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn infinite_loop_is_killed_within_timeout() {
        let html = r#"<body><script>while(true){}</script></body>"#;
        let opts = JsRunOpts {
            timeout_ms: 150,
            ..JsRunOpts::default()
        };

        let t0 = Instant::now();
        let err = run_js_sandbox(html, "https://example.com/", &opts, |_, _, _| {
            JsFetchOutcome::Skipped
        })
        .unwrap_err();
        let elapsed = t0.elapsed();

        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(elapsed.as_millis() < 1000, "interrupt took {elapsed:?}");
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn memory_bomb_is_stopped_by_memory_limit() {
        let html = r#"<body><script>
            let a = [];
            while (true) a.push(new Uint8Array(1024 * 1024));
        </script></body>"#;
        let opts = JsRunOpts {
            timeout_ms: 5_000,
            ..JsRunOpts::default()
        };

        let err = run_js_sandbox(html, "https://example.com/", &opts, |_, _, _| {
            JsFetchOutcome::Skipped
        })
        .unwrap_err();

        assert!(err.contains("memory"), "unexpected error: {err}");
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn ad_tracker_script_is_skipped_without_consuming_subrequests() {
        let html = r#"<!doctype html><html><head>
            <script src="https://www.googletagmanager.com/gtag/js"></script>
        </head><body><div id="root"></div><script>
            document.getElementById('root').textContent = 'Clean';
        </script></body></html>"#;

        let mut fetch_calls = 0u32;
        let opts = JsRunOpts {
            cross_origin_scripts: true,
            ..JsRunOpts::default()
        };
        let res = run_js_sandbox(html, "https://example.com/", &opts, |_, _, _| {
            fetch_calls += 1;
            JsFetchOutcome::Error("should not be called".into())
        })
        .expect("page with skipped tracker should succeed");

        assert_eq!(fetch_calls, 0);
        assert_eq!(res.subrequests, 0);
        assert_eq!(res.subrequests_failed, 0);
        assert_eq!(res.scripts_skipped, 1);
        assert!(res.html.contains("Clean"));
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn es_modules_and_selectors_work() {
        let html = r#"<!doctype html><html><body>
            <ul id="list"><li class="item">one</li><li class="item">two</li></ul>
            <div id="target"></div>
            <script type="module" src="/app.js"></script>
        </body></html>"#;

        let res = run_js_sandbox(html, "https://site.test/", &JsRunOpts::default(), |_, url, _| {
            match url {
                "https://site.test/app.js" => JsFetchOutcome::Ok(JsSubResponse {
                    status: 200,
                    content_type: "application/javascript".into(),
                    url: url.into(),
                    body: br#"import { label } from './helper.js';
                        const items = [...document.querySelectorAll('#list > li.item')].map(el => el.textContent);
                        document.getElementById('target').innerHTML = `<span>${label}: ${items.join(',')}</span>`;"#
                        .to_vec(),
                }),
                "https://site.test/helper.js" => JsFetchOutcome::Ok(JsSubResponse {
                    status: 200,
                    content_type: "application/javascript".into(),
                    url: url.into(),
                    body: b"export const label = 'Items';".to_vec(),
                }),
                _ => JsFetchOutcome::Error("404".into()),
            }
        })
        .expect("module graph should execute");

        assert!(
            res.html.contains("<span>Items: one,two</span>"),
            "{}",
            res.html
        );
        assert_eq!(res.subrequests, 2);
        assert_eq!(res.exceptions, 0);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn fetch_callback_time_is_excluded_from_script_timeout() {
        let html = r#"<body><div id="d"></div><script>
            fetch('/slow').then(r => r.text()).then(t => {
                document.getElementById('d').textContent = t;
            });
        </script></body>"#;
        let opts = JsRunOpts {
            timeout_ms: 40,
            ..JsRunOpts::default()
        };

        let res = run_js_sandbox(html, "https://site.test/", &opts, |_, url, _| {
            std::thread::sleep(std::time::Duration::from_millis(60));
            JsFetchOutcome::Ok(JsSubResponse {
                status: 200,
                content_type: "text/plain".into(),
                url: url.into(),
                body: b"Survived".to_vec(),
            })
        })
        .expect("host fetch duration must not count against JS timeout");

        assert!(res.html.contains("Survived"), "{}", res.html);
        assert_eq!(res.subrequests, 1);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn dom_apis_selectors_xhr_and_lone_surrogates() {
        let html = r#"<body>
            <div id="box" class="a b" data-item-id="9"><p>First</p><p class="pick">Second</p></div>
            <div id="out"></div>
            <script>
                const box = document.getElementById('box');
                box.classList.add('c');
                box.classList.remove('a');
                box.style.display = 'flex';
                box.dataset.roleName = 'card';
                const pick = box.querySelector(':scope > p.pick:not(:first-child)');
                const hasCheck = box.matches('div:has(> p.pick)');
                const xhr = new XMLHttpRequest();
                xhr.open('POST', '/echo', false);
                xhr.send('hi');
                const parsed = new DOMParser().parseFromString('<b id="p">ok</b>', 'text/html');
                const badSurrogate = '😀'.slice(0, 1);
                document.getElementById('out').textContent =
                    [box.className, box.style.display, box.getAttribute('data-role-name'),
                     pick.textContent, hasCheck, xhr.responseText, parsed.getElementById('p').textContent,
                     atob(btoa('ok')), badSurrogate].join('|');
            </script>
        </body>"#;

        let res = run_js_sandbox(
            html,
            "https://site.test/",
            &JsRunOpts::default(),
            |m, u, b| {
                assert_eq!(m, "POST");
                assert_eq!(u, "https://site.test/echo");
                assert_eq!(b, Some(&b"hi"[..]));
                JsFetchOutcome::Ok(JsSubResponse {
                    status: 200,
                    content_type: "text/plain".into(),
                    url: u.into(),
                    body: b"xhr-ok".to_vec(),
                })
            },
        )
        .expect("DOM APIs + XHR + surrogate sanitization should succeed");

        assert!(
            res.html
                .contains("b c|flex|card|Second|true|xhr-ok|ok|ok|\u{FFFD}"),
            "{}",
            res.html
        );
        assert_eq!(res.exceptions, 0);
        assert!(!res.has_fatal_exception);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn css_selector_length_limit_counts_utf8_bytes() {
        let html = r#"<body><div id="out"></div><script>
            const out = document.getElementById('out');
            const limit = 'é'.repeat(32768);
            out.matches(limit);
            try {
                document.querySelector(limit + 'x');
            } catch (e) {
                out.textContent = e.name + ': ' + e.message;
            }
        </script></body>"#;
        let res = run_js_sandbox(
            html,
            "https://site.test/",
            &JsRunOpts::default(),
            |_, _, _| JsFetchOutcome::Skipped,
        )
        .unwrap();
        assert_eq!(res.exceptions, 0);
        assert!(res.html.contains(">SyntaxError: selector too long</div>"));
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn compound_css_selector_exhausts_budget_before_deadline() {
        let html = format!(
            r#"<body>{}<span id="leaf"></span>{}<script>
                const leaf = document.getElementById('leaf');
                leaf.matches('.x'.repeat(16384) + ' span');
            </script></body>"#,
            "<div>".repeat(128),
            "</div>".repeat(128),
        );
        let opts = JsRunOpts {
            timeout_ms: 250,
            ..JsRunOpts::default()
        };
        let start = Instant::now();
        let res = run_js_sandbox(&html, "https://site.test/", &opts, |_, _, _| {
            JsFetchOutcome::Skipped
        })
        .unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < u128::from(opts.timeout_ms),
            "{elapsed:?}"
        );
        assert_eq!(res.exceptions, 1);
        assert!(
            res.first_error
                .as_deref()
                .is_some_and(|e| e.contains("interrupted")),
            "{:?}",
            res.first_error
        );
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn deep_css_not_selector_does_not_overflow_stack() {
        let html = r#"<body><div id="out">ok</div><script>
            const sel = ':not('.repeat(500) + 'span' + ')'.repeat(500);
            const matched = document.querySelector(sel);
            document.getElementById('out').textContent = matched === null ? 'bounded' : 'matched';
        </script></body>"#;

        let res = run_js_sandbox(
            html,
            "https://site.test/",
            &JsRunOpts::default(),
            |_, _, _| JsFetchOutcome::Skipped,
        )
        .expect("deep CSS :not() selector should complete cleanly");

        assert!(res.html.contains("bounded"), "{}", res.html);
        assert_eq!(res.exceptions, 0);
        assert!(!res.has_fatal_exception);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn deep_dom_append_chain_is_bounded() {
        let html = r#"<body><div id="root"></div><div id="out"></div><script>
            let cur = document.getElementById('root');
            let caught = null;
            for (let i = 0; i < 2000; i++) {
                const child = document.createElement('div');
                try {
                    cur.appendChild(child);
                    cur = child;
                } catch (e) {
                    caught = e.name;
                    break;
                }
            }
            document.getElementById('out').textContent = caught || 'unbounded';
        </script></body>"#;

        let res = run_js_sandbox(
            html,
            "https://site.test/",
            &JsRunOpts::default(),
            |_, _, _| JsFetchOutcome::Skipped,
        )
        .expect("deep appendChild chain should be cleanly bounded");

        assert!(res.html.contains("RangeError"), "{}", res.html);
        assert_eq!(res.exceptions, 0);
        assert!(!res.has_fatal_exception);
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn serialization_is_bounded_by_memory_limit() {
        let chunk = "a".repeat(4096);
        let html = format!(
            r#"<body><div id="root"></div><script>
                const root = document.getElementById('root');
                const chunk = "{}";
                for (let i = 0; i < 600; i++) {{
                    const el = document.createElement('p');
                    el.textContent = chunk;
                    root.appendChild(el);
                }}
            </script></body>"#,
            chunk
        );
        let opts = JsRunOpts {
            memory_limit: 2 * 1024 * 1024,
            timeout_ms: 5_000,
            ..JsRunOpts::default()
        };
        let err = run_js_sandbox(&html, "https://site.test/", &opts, |_, _, _| {
            JsFetchOutcome::Skipped
        })
        .unwrap_err();
        assert!(err.contains("memory"), "unexpected error: {err}");
    }

    #[cfg(rc_has_js_sandbox)]
    #[test]
    fn exponential_css_combinator_is_bounded() {
        let html = r#"<body><div id="root"></div><div id="out"></div><script>
            let cur = document.getElementById('root');
            for (let i = 0; i < 120; i++) {
                const d = document.createElement('div');
                cur.appendChild(d);
                cur = d;
            }
            const leaf = document.createElement('span');
            cur.appendChild(leaf);
            let outcome = 'matched';
            try {
                document.querySelectorAll('a div div div div div div div span');
            } catch (e) {
                outcome = e.name;
            }
            document.getElementById('out').textContent = outcome;
        </script></body>"#;
        let opts = JsRunOpts {
            timeout_ms: 250,
            ..JsRunOpts::default()
        };
        let t0 = Instant::now();
        let res = run_js_sandbox(html, "https://site.test/", &opts, |_, _, _| {
            JsFetchOutcome::Skipped
        });
        let elapsed = t0.elapsed();
        assert!(
            elapsed.as_millis() < 1500,
            "pathological CSS combinator hung for {elapsed:?}"
        );
        if let Ok(r) = res {
            assert!(
                r.exceptions >= 1
                    && r.first_error
                        .as_deref()
                        .unwrap_or("")
                        .contains("interrupted"),
                "expected interrupted exception, got exceptions={} err={:?}",
                r.exceptions,
                r.first_error
            );
        }
    }
}
