#ifndef RC_JS_SANDBOX_H
#define RC_JS_SANDBOX_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum {
    RC_JS_FETCH_OK = 0,
    RC_JS_FETCH_SKIPPED = 1,
    RC_JS_FETCH_ERROR = 2
} RcJsFetchStatus;

typedef struct {
    RcJsFetchStatus kind;
    uint16_t http_status;
    const char *content_type;
    size_t content_type_len;
    const char *final_url;
    size_t final_url_len;
    const uint8_t *body;
    size_t body_len;
    void (*free_fn)(void *user_ctx, void *payload);
    void *payload;
} RcJsFetchResp;

typedef int (*rc_js_fetch_fn)(
    void *user_ctx,
    const char *method,
    size_t method_len,
    const char *url,
    size_t url_len,
    const uint8_t *body,
    size_t body_len,
    RcJsFetchResp *out_resp
);

typedef struct {
    size_t memory_limit;
    size_t stack_limit;
    uint32_t timeout_ms;
    uint32_t max_subrequests;
    uint32_t max_virtual_ms;
    const char *user_agent;
    size_t user_agent_len;
    int cross_origin_scripts;
    rc_js_fetch_fn fetch_fn;
    void *fetch_ctx;
} RcJsRunOpts;

typedef enum {
    RC_JS_OK = 0,
    RC_JS_ERR_TIMEOUT = 1,
    RC_JS_ERR_OOM = 2,
    RC_JS_ERR_INIT = 3
} RcJsStatus;

typedef struct {
    RcJsStatus status;
    char *html;
    size_t html_len;
    size_t nodes_added;
    size_t text_added;
    uint32_t scripts_executed;
    uint32_t scripts_skipped;
    uint32_t exceptions;
    uint8_t has_fatal_exception;
    uint32_t subrequests;
    uint32_t subrequests_failed;
    uint32_t virtual_ms;
    char *navigation_url;
    size_t navigation_url_len;
    char *cookies_written;
    size_t cookies_written_len;
    char *first_error;
    size_t first_error_len;
} RcJsRunResult;

/* Runs HTML + inline/external scripts in a bounded QuickJS-NG micro-DOM sandbox. */
int rc_js_sandbox_run(
    const char *html,
    size_t html_len,
    const char *base_url,
    size_t base_url_len,
    const RcJsRunOpts *opts,
    RcJsRunResult *out
);

/* Releases all heap buffers owned by `res`; safe on zeroed or partial results. */
void rc_js_sandbox_result_free(RcJsRunResult *res);

#ifdef __cplusplus
}
#endif

#endif
