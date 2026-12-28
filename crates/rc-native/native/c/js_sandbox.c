#include "js_sandbox.h"
#include "quickjs.h"

#include <ctype.h>
#include <errno.h>
#include <limits.h>
#include <math.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define RC_NODE_ELEMENT 1
#define RC_NODE_TEXT 3
#define RC_NODE_COMMENT 8
#define RC_NODE_DOCUMENT 9
#define RC_NODE_DOCUMENT_TYPE 10
#define RC_NODE_DOCUMENT_FRAGMENT 11

#define RC_NS_HTML 0
#define RC_NS_SVG 1
#define RC_NS_MATHML 2

#define RC_PROTO_ELEMENT 0
#define RC_PROTO_TEXT 1
#define RC_PROTO_COMMENT 2
#define RC_PROTO_FRAGMENT 3
#define RC_PROTO_OTHER 4
#define RC_PROTO_COUNT 5

#define RC_DEFAULT_MEM_LIMIT (64u * 1024u * 1024u)
#define RC_DEFAULT_STACK_LIMIT (1024u * 1024u)
#define RC_DEFAULT_TIMEOUT_MS 500u
#define RC_DEFAULT_MAX_SUBREQ 8u
#define RC_DEFAULT_VIRTUAL_MS 60000u
#define RC_MAX_SUBRESP_BYTES (4u * 1024u * 1024u)
#define RC_MAX_SERIALIZE_BYTES (16u * 1024u * 1024u)

#define RC_CHARGE_NODE 256u
#define RC_CHARGE_ATTR 160u
#define RC_MAX_PARSE_DEPTH 512u
#define RC_MAX_DOM_DEPTH 512
#define RC_MAX_CSS_DEPTH 32
#define RC_MAX_COOKIES 64u
#define RC_MAX_COOKIE_BYTES 4096u
#define RC_MAX_MODULES 256u

typedef struct {
    char *data;
    size_t len;
    size_t cap;
    size_t max_len;
} RcStrBuf;

typedef struct {
    char *name;
    size_t name_len;
    char *value;
    size_t value_len;
} RcJsAttr;

typedef struct RcJsNode {
    uint8_t type;
    uint8_t ns;
    uint8_t is_original;
    uint8_t counted;
    char *name;
    size_t name_len;
    char *data;
    size_t data_len;
    RcJsAttr *attrs;
    size_t attr_count;
    size_t attr_cap;
    struct RcJsNode *parent;
    struct RcJsNode *first_child;
    struct RcJsNode *last_child;
    struct RcJsNode *next_sibling;
    struct RcJsNode *prev_sibling;
    struct RcJsNode *content;
    struct RcJsNode *all_next;
    JSValue js_obj;
} RcJsNode;

typedef struct {
    JSValue promise;
    JSValue reason;
} RcRejection;

typedef struct {
    char *name;
    char *line;
} RcCookieEntry;

typedef struct {
    const RcJsRunOpts *opts;
    size_t memory_limit;
    uint32_t max_subrequests;
    uint32_t max_virtual_ms;
    JSRuntime *rt;
    JSContext *ctx;
    JSClassID node_class;
    JSValue protos[RC_PROTO_COUNT];
    uint8_t protos_installed;
    JSValue step;
    JSValue resolve_module;
    RcJsNode *doc;
    RcJsNode *all_nodes;

    RcRejection *rejections;
    size_t rej_count;
    size_t rej_cap;

    char **modules;
    size_t mod_count;
    size_t mod_cap;

    RcCookieEntry cookies[RC_MAX_COOKIES];
    size_t cookie_count;

    int64_t deadline_ns;
    uint32_t virtual_ms;
    size_t dom_bytes;
    uint8_t timed_out;
    uint8_t out_of_memory;
    uint8_t has_fatal;

    uint32_t scripts_executed;
    uint32_t scripts_skipped;
    uint32_t exceptions;
    uint32_t subrequests;
    uint32_t subrequests_failed;
    uint32_t missing_calls;

    char *navigation;
    char *first_error;
    char *first_fatal;
    char *base_url;
} RcJsEngine;

/* ---- Utility helpers ---- */

static int64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

static int64_t unix_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

static char *rc_strdup_len(const char *s, size_t len) {
    char *p = (char *)malloc(len + 1);
    if (!p) return NULL;
    if (len > 0 && s) memcpy(p, s, len);
    p[len] = '\0';
    return p;
}

static bool ascii_ieq(const char *a, size_t alen, const char *b, size_t blen) {
    if (alen != blen) return false;
    for (size_t i = 0; i < alen; i++) {
        unsigned char ca = (unsigned char)a[i];
        unsigned char cb = (unsigned char)b[i];
        if (tolower(ca) != tolower(cb)) return false;
    }
    return true;
}

static bool ascii_ieq_cstr(const char *a, size_t alen, const char *b) {
    return ascii_ieq(a, alen, b, strlen(b));
}

static bool ascii_istarts_with(const char *s, size_t slen, const char *pfx) {
    size_t plen = strlen(pfx);
    if (slen < plen) return false;
    return ascii_ieq(s, plen, pfx, plen);
}

static bool sb_reserve(RcStrBuf *sb, size_t extra) {
    if (extra > SIZE_MAX - sb->len - 1) return false;
    if (sb->max_len > 0 && (extra > sb->max_len || sb->len + extra > sb->max_len)) return false;
    size_t needed = sb->len + extra + 1;
    if (needed <= sb->cap) return true;
    size_t new_cap = sb->cap ? sb->cap : 64;
    while (new_cap < needed) {
        if (new_cap > SIZE_MAX / 2) {
            new_cap = needed;
            break;
        }
        new_cap *= 2;
    }
    if (sb->max_len > 0 && new_cap > sb->max_len + 1) {
        new_cap = sb->max_len + 1;
    }
    char *p = (char *)realloc(sb->data, new_cap);
    if (!p) return false;
    sb->data = p;
    sb->cap = new_cap;
    return true;
}

static bool sb_append(RcStrBuf *sb, const char *s, size_t len) {
    if (!sb_reserve(sb, len)) return false;
    if (len > 0 && s) memcpy(sb->data + sb->len, s, len);
    sb->len += len;
    sb->data[sb->len] = '\0';
    return true;
}

static bool sb_append_c(RcStrBuf *sb, char c) {
    return sb_append(sb, &c, 1);
}

static bool sb_append_str(RcStrBuf *sb, const char *s) {
    return sb_append(sb, s, strlen(s));
}

static void sb_free(RcStrBuf *sb) {
    free(sb->data);
    sb->data = NULL;
    sb->len = 0;
    sb->cap = 0;
}

static bool sb_append_utf8(RcStrBuf *sb, uint32_t cp) {
    char buf[4];
    size_t n = 0;
    if (cp == 0 || cp > 0x10FFFFu || (cp >= 0xD800u && cp <= 0xDFFFu)) {
        cp = 0xFFFDu;
    }
    if (cp < 0x80u) {
        buf[0] = (char)cp;
        n = 1;
    } else if (cp < 0x800u) {
        buf[0] = (char)(0xC0u | (cp >> 6));
        buf[1] = (char)(0x80u | (cp & 0x3Fu));
        n = 2;
    } else if (cp < 0x10000u) {
        buf[0] = (char)(0xE0u | (cp >> 12));
        buf[1] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
        buf[2] = (char)(0x80u | (cp & 0x3Fu));
        n = 3;
    } else {
        buf[0] = (char)(0xF0u | (cp >> 18));
        buf[1] = (char)(0x80u | ((cp >> 12) & 0x3Fu));
        buf[2] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
        buf[3] = (char)(0x80u | (cp & 0x3Fu));
        n = 4;
    }
    return sb_append(sb, buf, n);
}

/* Normalizes arbitrary bytes (including lone surrogates) into valid UTF-8. */
static bool sanitize_utf8(const char *src, size_t len, RcStrBuf *out) {
    size_t i = 0;
    while (i < len) {
        unsigned char b0 = (unsigned char)src[i];
        if (b0 < 0x80u) {
            if (!sb_append_c(out, (char)b0)) return false;
            i++;
        } else if ((b0 & 0xE0u) == 0xC0u && i + 1 < len) {
            unsigned char b1 = (unsigned char)src[i + 1];
            uint32_t cp = ((uint32_t)(b0 & 0x1Fu) << 6) | (uint32_t)(b1 & 0x3Fu);
            if ((b1 & 0xC0u) == 0x80u && cp >= 0x80u) {
                if (!sb_append(out, src + i, 2)) return false;
                i += 2;
            } else {
                if (!sb_append_utf8(out, 0xFFFDu)) return false;
                i++;
            }
        } else if ((b0 & 0xF0u) == 0xE0u && i + 2 < len) {
            unsigned char b1 = (unsigned char)src[i + 1];
            unsigned char b2 = (unsigned char)src[i + 2];
            uint32_t cp = ((uint32_t)(b0 & 0x0Fu) << 12) | ((uint32_t)(b1 & 0x3Fu) << 6) | (uint32_t)(b2 & 0x3Fu);
            if ((b1 & 0xC0u) == 0x80u && (b2 & 0xC0u) == 0x80u && cp >= 0x800u && !(cp >= 0xD800u && cp <= 0xDFFFu)) {
                if (!sb_append(out, src + i, 3)) return false;
                i += 3;
            } else {
                if (!sb_append_utf8(out, 0xFFFDu)) return false;
                i++;
            }
        } else if ((b0 & 0xF8u) == 0xF0u && i + 3 < len) {
            unsigned char b1 = (unsigned char)src[i + 1];
            unsigned char b2 = (unsigned char)src[i + 2];
            unsigned char b3 = (unsigned char)src[i + 3];
            uint32_t cp = ((uint32_t)(b0 & 0x07u) << 18) | ((uint32_t)(b1 & 0x3Fu) << 12) |
                          ((uint32_t)(b2 & 0x3Fu) << 6) | (uint32_t)(b3 & 0x3Fu);
            if ((b1 & 0xC0u) == 0x80u && (b2 & 0xC0u) == 0x80u && (b3 & 0xC0u) == 0x80u &&
                cp >= 0x10000u && cp <= 0x10FFFFu) {
                if (!sb_append(out, src + i, 4)) return false;
                i += 4;
            } else {
                if (!sb_append_utf8(out, 0xFFFDu)) return false;
                i++;
            }
        } else {
            if (!sb_append_utf8(out, 0xFFFDu)) return false;
            i++;
        }
    }
    if (!out->data && !sb_append(out, "", 0)) return false;
    return true;
}

/* ---- URL skip list (ads, trackers, analytics, WAF) ---- */

static bool host_matches_domain(const char *host, size_t hlen, const char *domain) {
    size_t dlen = strlen(domain);
    if (hlen < dlen) return false;
    if (hlen == dlen) return ascii_ieq(host, hlen, domain, dlen);
    return host[hlen - dlen - 1] == '.' && ascii_ieq(host + hlen - dlen, dlen, domain, dlen);
}

static bool str_contains_ci(const char *hay, size_t hlen, const char *needle) {
    size_t nlen = strlen(needle);
    if (nlen == 0) return true;
    if (hlen < nlen) return false;
    for (size_t i = 0; i <= hlen - nlen; i++) {
        if (ascii_ieq(hay + i, nlen, needle, nlen)) return true;
    }
    return false;
}

static bool rc_js_should_skip_url(const char *url, size_t len) {
    static const char *const skip_domains[] = {
        "googletagmanager.com",
        "google-analytics.com",
        "analytics.google.com",
        "googlesyndication.com",
        "googleadservices.com",
        "doubleclick.net",
        "connect.facebook.net",
        "analytics.tiktok.com",
        "ads-twitter.com",
        "snap.licdn.com",
        "ads.linkedin.com",
        "sc-static.net",
        "hotjar.com",
        "clarity.ms",
        "segment.com",
        "segment.io",
        "mixpanel.com",
        "mxpnl.com",
        "amplitude.com",
        "heapanalytics.com",
        "fullstory.com",
        "sentry-cdn.com",
        "sentry.io",
        "bugsnag.com",
        "newrelic.com",
        "nr-data.net",
        "datadoghq-browser-agent.com",
        "plausible.io",
        "mc.yandex.ru",
        "adnxs.com",
        "criteo.com",
        "criteo.net",
        "taboola.com",
        "outbrain.com",
        "pubmatic.com",
        "rubiconproject.com",
        "openx.net",
        "amazon-adsystem.com",
        "cookielaw.org",
        "onetrust.com",
        "cookiebot.com",
        "quantserve.com",
        "scorecardresearch.com",
        "chartbeat.com",
        "optimizely.com",
        "challenges.cloudflare.com",
        "recaptcha.net",
        "hcaptcha.com",
        "arkoselabs.com",
        "funcaptcha.com",
        "perimeterx.net",
        "px-cdn.net",
        "datadome.co",
        "kasada.io",
    };
    const char *scheme_end = NULL;
    for (size_t i = 0; i + 2 < len; i++) {
        if (url[i] == ':' && url[i + 1] == '/' && url[i + 2] == '/') {
            scheme_end = url + i + 3;
            break;
        }
    }
    if (!scheme_end) return false;
    const char *host_start = scheme_end;
    const char *end = url + len;
    const char *path_start = end;
    for (const char *p = host_start; p < end; p++) {
        if (*p == '/' || *p == '?' || *p == '#') {
            path_start = p;
            break;
        }
    }
    const char *at = NULL;
    for (const char *p = host_start; p < path_start; p++) {
        if (*p == '@') at = p;
    }
    if (at) host_start = at + 1;
    const char *host_end = path_start;
    for (const char *p = host_start; p < path_start; p++) {
        if (*p == ':' && *host_start != '[') {
            host_end = p;
            break;
        }
    }
    size_t hlen = (size_t)(host_end - host_start);
    for (size_t i = 0; i < sizeof(skip_domains) / sizeof(skip_domains[0]); i++) {
        if (host_matches_domain(host_start, hlen, skip_domains[i])) return true;
    }
    if (ascii_istarts_with(host_start, hlen, "adservice.google.")) return true;
    if (ascii_istarts_with(host_start, hlen, "matomo.")) return true;

    size_t path_len = (size_t)(end - path_start);
    if (str_contains_ci(path_start, path_len, "/cdn-cgi/challenge-platform/")) return true;
    if ((host_matches_domain(host_start, hlen, "google.com") ||
         host_matches_domain(host_start, hlen, "gstatic.com")) &&
        str_contains_ci(path_start, path_len, "/recaptcha")) {
        return true;
    }
    if (host_matches_domain(host_start, hlen, "s.pinimg.com") &&
        str_contains_ci(path_start, path_len, "/ct/")) {
        return true;
    }
    if (host_matches_domain(host_start, hlen, "redditstatic.com") &&
        str_contains_ci(path_start, path_len, "/ads")) {
        return true;
    }
    return false;
}

/* ---- DOM tree ---- */

static bool engine_charge(RcJsEngine *e, size_t bytes) {
    if (bytes > SIZE_MAX - e->dom_bytes) {
        e->dom_bytes = SIZE_MAX;
    } else {
        e->dom_bytes += bytes;
    }
    if (e->dom_bytes > e->memory_limit) {
        e->out_of_memory = 1;
        return false;
    }
    return true;
}

static RcJsNode *node_alloc(RcJsEngine *e, uint8_t type, uint8_t ns, uint8_t is_original) {
    if (!is_original && !engine_charge(e, RC_CHARGE_NODE)) return NULL;
    RcJsNode *n = (RcJsNode *)calloc(1, sizeof(RcJsNode));
    if (!n) {
        e->out_of_memory = 1;
        return NULL;
    }
    n->type = type;
    n->ns = ns;
    n->is_original = is_original;
    n->js_obj = JS_UNDEFINED;
    n->all_next = e->all_nodes;
    e->all_nodes = n;
    return n;
}

static RcJsNode *node_create_element(RcJsEngine *e, const char *name, size_t len, uint8_t ns, uint8_t is_original) {
    if (!is_original && !engine_charge(e, len)) return NULL;
    RcJsNode *n = node_alloc(e, RC_NODE_ELEMENT, ns, is_original);
    if (!n) return NULL;
    n->name = (char *)malloc(len + 1);
    if (!n->name) {
        e->out_of_memory = 1;
        return NULL;
    }
    for (size_t i = 0; i < len; i++) {
        n->name[i] = (ns == RC_NS_HTML) ? (char)tolower((unsigned char)name[i]) : name[i];
    }
    n->name[len] = '\0';
    n->name_len = len;
    if (ns == RC_NS_HTML && ascii_ieq_cstr(n->name, n->name_len, "template")) {
        n->content = node_alloc(e, RC_NODE_DOCUMENT_FRAGMENT, RC_NS_HTML, is_original);
        if (!n->content) return NULL;
    }
    return n;
}

static RcJsNode *node_create_data(RcJsEngine *e, uint8_t type, const char *data, size_t len, uint8_t is_original) {
    if (!is_original && !engine_charge(e, len)) return NULL;
    RcJsNode *n = node_alloc(e, type, RC_NS_HTML, is_original);
    if (!n) return NULL;
    n->data = rc_strdup_len(data, len);
    if (!n->data) {
        e->out_of_memory = 1;
        return NULL;
    }
    n->data_len = len;
    return n;
}

static void node_detach(RcJsNode *node) {
    RcJsNode *p = node->parent;
    if (!p) return;
    if (node->prev_sibling) node->prev_sibling->next_sibling = node->next_sibling;
    else p->first_child = node->next_sibling;
    if (node->next_sibling) node->next_sibling->prev_sibling = node->prev_sibling;
    else p->last_child = node->prev_sibling;
    node->parent = NULL;
    node->prev_sibling = NULL;
    node->next_sibling = NULL;
}

static void node_insert_before(RcJsNode *parent, RcJsNode *node, RcJsNode *ref) {
    node_detach(node);
    node->parent = parent;
    if (!ref) {
        node->prev_sibling = parent->last_child;
        node->next_sibling = NULL;
        if (parent->last_child) parent->last_child->next_sibling = node;
        else parent->first_child = node;
        parent->last_child = node;
    } else {
        node->next_sibling = ref;
        node->prev_sibling = ref->prev_sibling;
        if (ref->prev_sibling) ref->prev_sibling->next_sibling = node;
        else parent->first_child = node;
        ref->prev_sibling = node;
    }
}

static bool node_is_within(const RcJsNode *node, const RcJsNode *ancestor) {
    for (const RcJsNode *at = node; at; at = at->parent) {
        if (at == ancestor) return true;
    }
    return false;
}

static RcJsNode *node_following(const RcJsNode *node, const RcJsNode *root) {
    if (node->first_child) return node->first_child;
    const RcJsNode *at = node;
    while (at && at != root) {
        if (at->next_sibling) return at->next_sibling;
        at = at->parent;
    }
    return NULL;
}

static const RcJsAttr *node_find_attr(const RcJsNode *el, const char *name, size_t nlen) {
    if (!el || el->type != RC_NODE_ELEMENT) return NULL;
    for (size_t i = 0; i < el->attr_count; i++) {
        if (el->ns == RC_NS_HTML) {
            if (ascii_ieq(el->attrs[i].name, el->attrs[i].name_len, name, nlen)) return &el->attrs[i];
        } else {
            if (el->attrs[i].name_len == nlen && memcmp(el->attrs[i].name, name, nlen) == 0) return &el->attrs[i];
        }
    }
    return NULL;
}

static bool node_set_attr(RcJsEngine *e, RcJsNode *el, const char *name, size_t nlen,
                          const char *val, size_t vlen, uint8_t is_original) {
    if (!is_original && !engine_charge(e, RC_CHARGE_ATTR + nlen + vlen)) return false;
    for (size_t i = 0; i < el->attr_count; i++) {
        bool match = (el->ns == RC_NS_HTML)
                         ? ascii_ieq(el->attrs[i].name, el->attrs[i].name_len, name, nlen)
                         : (el->attrs[i].name_len == nlen && memcmp(el->attrs[i].name, name, nlen) == 0);
        if (match) {
            char *nv = rc_strdup_len(val, vlen);
            if (!nv) {
                e->out_of_memory = 1;
                return false;
            }
            free(el->attrs[i].value);
            el->attrs[i].value = nv;
            el->attrs[i].value_len = vlen;
            return true;
        }
    }
    if (el->attr_count == el->attr_cap) {
        size_t ncap = el->attr_cap ? el->attr_cap * 2 : 4;
        RcJsAttr *na = (RcJsAttr *)realloc(el->attrs, ncap * sizeof(RcJsAttr));
        if (!na) {
            e->out_of_memory = 1;
            return false;
        }
        el->attrs = na;
        el->attr_cap = ncap;
    }
    char *nn = (char *)malloc(nlen + 1);
    char *nv = rc_strdup_len(val, vlen);
    if (!nn || !nv) {
        free(nn);
        free(nv);
        e->out_of_memory = 1;
        return false;
    }
    for (size_t i = 0; i < nlen; i++) {
        nn[i] = (el->ns == RC_NS_HTML) ? (char)tolower((unsigned char)name[i]) : name[i];
    }
    nn[nlen] = '\0';
    el->attrs[el->attr_count].name = nn;
    el->attrs[el->attr_count].name_len = nlen;
    el->attrs[el->attr_count].value = nv;
    el->attrs[el->attr_count].value_len = vlen;
    el->attr_count++;
    return true;
}

static void node_remove_attr(RcJsNode *el, const char *name, size_t nlen) {
    for (size_t i = 0; i < el->attr_count; i++) {
        bool match = (el->ns == RC_NS_HTML)
                         ? ascii_ieq(el->attrs[i].name, el->attrs[i].name_len, name, nlen)
                         : (el->attrs[i].name_len == nlen && memcmp(el->attrs[i].name, name, nlen) == 0);
        if (match) {
            free(el->attrs[i].name);
            free(el->attrs[i].value);
            if (i + 1 < el->attr_count) {
                memmove(&el->attrs[i], &el->attrs[i + 1], (el->attr_count - i - 1) * sizeof(RcJsAttr));
            }
            el->attr_count--;
            return;
        }
    }
}

static RcJsNode *node_clone_tree(RcJsEngine *e, const RcJsNode *src, bool deep, int depth) {
    if (depth > RC_MAX_DOM_DEPTH) return NULL;
    RcJsNode *copy = NULL;
    if (src->type == RC_NODE_ELEMENT) {
        copy = node_create_element(e, src->name ? src->name : "", src->name_len, src->ns, 0);
        if (!copy) return NULL;
        for (size_t i = 0; i < src->attr_count; i++) {
            if (!node_set_attr(e, copy, src->attrs[i].name, src->attrs[i].name_len,
                               src->attrs[i].value, src->attrs[i].value_len, 0)) {
                return NULL;
            }
        }
        if (deep && src->content && copy->content) {
            for (const RcJsNode *c = src->content->first_child; c; c = c->next_sibling) {
                RcJsNode *cc = node_clone_tree(e, c, true, depth + 1);
                if (!cc) return NULL;
                node_insert_before(copy->content, cc, NULL);
            }
        }
    } else if (src->type == RC_NODE_TEXT || src->type == RC_NODE_COMMENT || src->type == RC_NODE_DOCUMENT_TYPE) {
        copy = node_create_data(e, src->type, src->data ? src->data : "", src->data_len, 0);
        if (!copy) return NULL;
    } else {
        copy = node_alloc(e, src->type, src->ns, 0);
        if (!copy) return NULL;
    }
    if (deep) {
        for (const RcJsNode *c = src->first_child; c; c = c->next_sibling) {
            RcJsNode *cc = node_clone_tree(e, c, true, depth + 1);
            if (!cc) return NULL;
            node_insert_before(copy, cc, NULL);
        }
    }
    return copy;
}

/* ---- HTML entities & parser ---- */

static const uint16_t CP1252_C1[32] = {
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021,
    0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D, 0x017D, 0x008F,
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
};

typedef struct {
    const char *name;
    uint32_t cp;
} RcNamedEntity;

static const RcNamedEntity NAMED_ENTITIES[] = {
    {"amp", '&'}, {"lt", '<'}, {"gt", '>'}, {"quot", '"'}, {"apos", '\''},
    {"nbsp", ' '}, {"mdash", 0x2014}, {"ndash", 0x2013}, {"hellip", 0x2026},
    {"copy", 0x00A9}, {"reg", 0x00AE}, {"trade", 0x2122}, {"laquo", 0x00AB},
    {"raquo", 0x00BB}, {"lsquo", 0x2018}, {"rsquo", 0x2019}, {"ldquo", 0x201C},
    {"rdquo", 0x201D}, {"times", 0x00D7}, {"divide", 0x00F7}, {"plusmn", 0x00B1},
    {"euro", 0x20AC}, {"pound", 0x00A3}, {"yen", 0x00A5}, {"cent", 0x00A2},
    {"bull", 0x2022}, {"middot", 0x00B7}, {"larr", 0x2190}, {"uarr", 0x2191},
    {"rarr", 0x2192}, {"darr", 0x2193}, {"deg", 0x00B0}, {"sect", 0x00A7},
    {"para", 0x00B6},
};

static bool decode_entities(const char *src, size_t len, RcStrBuf *out) {
    size_t i = 0;
    while (i < len) {
        if (src[i] != '&') {
            size_t start = i;
            while (i < len && src[i] != '&') i++;
            if (!sb_append(out, src + start, i - start)) return false;
            continue;
        }
        size_t semi = 0;
        for (size_t j = i + 1; j < len && j < i + 16; j++) {
            unsigned char c = (unsigned char)src[j];
            if (c == ';') {
                semi = j;
                break;
            }
            if (c == '&' || c == '<' || isspace(c)) break;
        }
        if (!semi) {
            if (!sb_append_c(out, '&')) return false;
            i++;
            continue;
        }
        const char *ref = src + i + 1;
        size_t rlen = semi - (i + 1);
        bool decoded = false;
        if (rlen >= 2 && ref[0] == '#') {
            bool hex = (ref[1] == 'x' || ref[1] == 'X');
            size_t start = hex ? 2 : 1;
            if (start < rlen) {
                uint32_t cp = 0;
                bool ok = true;
                for (size_t k = start; k < rlen; k++) {
                    unsigned char d = (unsigned char)ref[k];
                    uint32_t v = 0;
                    if (d >= '0' && d <= '9') v = (uint32_t)(d - '0');
                    else if (hex && d >= 'a' && d <= 'f') v = (uint32_t)(10 + d - 'a');
                    else if (hex && d >= 'A' && d <= 'F') v = (uint32_t)(10 + d - 'A');
                    else {
                        ok = false;
                        break;
                    }
                    if (cp <= 0x10FFFFu) cp = cp * (hex ? 16u : 10u) + v;
                }
                if (ok) {
                    if (cp == 0) cp = 0xFFFDu;
                    else if (cp >= 0x80u && cp <= 0x9Fu) cp = CP1252_C1[cp - 0x80u];
                    if (!sb_append_utf8(out, cp)) return false;
                    decoded = true;
                }
            }
        } else {
            for (size_t k = 0; k < sizeof(NAMED_ENTITIES) / sizeof(NAMED_ENTITIES[0]); k++) {
                if (strlen(NAMED_ENTITIES[k].name) == rlen &&
                    memcmp(NAMED_ENTITIES[k].name, ref, rlen) == 0) {
                    if (!sb_append_utf8(out, NAMED_ENTITIES[k].cp)) return false;
                    decoded = true;
                    break;
                }
            }
        }
        if (decoded) {
            i = semi + 1;
        } else {
            if (!sb_append_c(out, '&')) return false;
            i++;
        }
    }
    return true;
}

static bool is_html_ws(char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f';
}

static bool is_void_tag(const char *tag, size_t len) {
    static const char *const voids[] = {
        "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame",
        "hr", "img", "input", "keygen", "link", "meta", "param", "source",
        "track", "wbr"
    };
    for (size_t i = 0; i < sizeof(voids) / sizeof(voids[0]); i++) {
        if (ascii_ieq_cstr(tag, len, voids[i])) return true;
    }
    return false;
}

static bool is_raw_text_tag(const char *tag, size_t len, bool *decode_ent) {
    static const char *const raw[] = {
        "script", "style", "xmp", "iframe", "noembed", "noframes", "plaintext", "noscript"
    };
    if (ascii_ieq_cstr(tag, len, "title") || ascii_ieq_cstr(tag, len, "textarea")) {
        *decode_ent = true;
        return true;
    }
    for (size_t i = 0; i < sizeof(raw) / sizeof(raw[0]); i++) {
        if (ascii_ieq_cstr(tag, len, raw[i])) {
            *decode_ent = false;
            return true;
        }
    }
    return false;
}

static bool tag_in_list(const char *tag, size_t len, const char *const *list, size_t count) {
    for (size_t i = 0; i < count; i++) {
        if (ascii_ieq_cstr(tag, len, list[i])) return true;
    }
    return false;
}

static bool is_head_meta_tag(const char *tag, size_t len) {
    static const char *const head_tags[] = {
        "base", "basefont", "bgsound", "link", "meta", "noframes", "noscript",
        "script", "style", "template", "title"
    };
    return tag_in_list(tag, len, head_tags, sizeof(head_tags) / sizeof(head_tags[0]));
}

static bool ends_p_tag(const char *tag, size_t len) {
    static const char *const tags[] = {
        "address", "article", "aside", "blockquote", "details", "div", "dl", "dt",
        "dd", "fieldset", "figcaption", "figure", "footer", "form", "h1", "h2",
        "h3", "h4", "h5", "h6", "header", "hr", "li", "main", "menu", "nav", "ol",
        "p", "pre", "search", "section", "table", "ul"
    };
    return tag_in_list(tag, len, tags, sizeof(tags) / sizeof(tags[0]));
}

typedef struct {
    RcJsNode *node;
    RcJsNode *container;
    uint8_t ns;
} RcParseFrame;

static bool append_text_node(RcJsEngine *e, RcJsNode *parent, const char *txt, size_t len, uint8_t is_original) {
    if (len == 0) return true;
    if (parent->last_child && parent->last_child->type == RC_NODE_TEXT) {
        RcJsNode *prev = parent->last_child;
        if (!is_original && !engine_charge(e, len)) return false;
        char *buf = (char *)realloc(prev->data, prev->data_len + len + 1);
        if (!buf) {
            e->out_of_memory = 1;
            return false;
        }
        memcpy(buf + prev->data_len, txt, len);
        prev->data_len += len;
        buf[prev->data_len] = '\0';
        prev->data = buf;
        if (!is_original) prev->is_original = 0;
        return true;
    }
    RcJsNode *tn = node_create_data(e, RC_NODE_TEXT, txt, len, is_original);
    if (!tn) return false;
    node_insert_before(parent, tn, NULL);
    return true;
}

static bool parse_html_into(RcJsEngine *e, RcJsNode *root, const char *src, size_t len,
                            bool is_fragment, uint8_t is_original) {
    RcParseFrame stack[RC_MAX_PARSE_DEPTH + 4];
    size_t sp = 0;
    stack[sp].node = root;
    stack[sp].container = root;
    stack[sp].ns = root->ns;
    sp++;

    RcJsNode *html_el = NULL;
    RcJsNode *head_el = NULL;
    RcJsNode *body_el = NULL;

    RcStrBuf tmp = {0};
    size_t i = 0;

    while (i < len) {
        if (src[i] != '<') {
            size_t start = i;
            while (i < len && src[i] != '<') i++;
            tmp.len = 0;
            if (!decode_entities(src + start, i - start, &tmp)) goto oom;
            bool only_ws = true;
            for (size_t k = 0; k < tmp.len; k++) {
                if (!is_html_ws(tmp.data[k])) {
                    only_ws = false;
                    break;
                }
            }
            if (!is_fragment && !body_el) {
                if (only_ws) continue;
                if (!html_el) {
                    html_el = node_create_element(e, "html", 4, RC_NS_HTML, is_original);
                    if (!html_el) goto oom;
                    node_insert_before(root, html_el, NULL);
                    stack[sp++] = (RcParseFrame){html_el, html_el, RC_NS_HTML};
                }
                while (sp > 1 && stack[sp - 1].node != html_el) sp--;
                body_el = node_create_element(e, "body", 4, RC_NS_HTML, is_original);
                if (!body_el) goto oom;
                node_insert_before(html_el, body_el, NULL);
                stack[sp++] = (RcParseFrame){body_el, body_el, RC_NS_HTML};
            }
            if (!append_text_node(e, stack[sp - 1].container, tmp.data ? tmp.data : "", tmp.len, is_original)) {
                goto oom;
            }
            continue;
        }

        if (i + 3 < len && memcmp(src + i, "<!--", 4) == 0) {
            size_t cstart = i + 4;
            size_t cend = len;
            for (size_t j = cstart; j + 2 < len; j++) {
                if (src[j] == '-' && src[j + 1] == '-' && src[j + 2] == '>') {
                    cend = j;
                    i = j + 3;
                    break;
                }
            }
            if (cend == len) i = len;
            RcJsNode *cn = node_create_data(e, RC_NODE_COMMENT, src + cstart, cend - cstart, is_original);
            if (!cn) goto oom;
            node_insert_before(stack[sp - 1].container, cn, NULL);
            continue;
        }

        if (i + 8 < len && memcmp(src + i, "<![CDATA[", 9) == 0) {
            size_t dstart = i + 9;
            size_t dend = len;
            for (size_t j = dstart; j + 2 < len; j++) {
                if (src[j] == ']' && src[j + 1] == ']' && src[j + 2] == '>') {
                    dend = j;
                    i = j + 3;
                    break;
                }
            }
            if (dend == len) i = len;
            if (!append_text_node(e, stack[sp - 1].container, src + dstart, dend - dstart, is_original)) goto oom;
            continue;
        }

        if (i + 1 < len && (src[i + 1] == '!' || src[i + 1] == '?')) {
            bool is_doctype = !is_fragment && i + 9 <= len && ascii_ieq(src + i, 9, "<!doctype", 9);
            size_t gt = i + 2;
            while (gt < len && src[gt] != '>') gt++;
            if (is_doctype && !html_el) {
                RcJsNode *dt = node_create_data(e, RC_NODE_DOCUMENT_TYPE, "html", 4, is_original);
                if (!dt) goto oom;
                node_insert_before(root, dt, NULL);
            }
            i = (gt < len) ? gt + 1 : len;
            continue;
        }

        bool is_close = (i + 1 < len && src[i + 1] == '/');
        size_t ns_pos = i + 1 + (is_close ? 1 : 0);
        if (ns_pos >= len || !isalpha((unsigned char)src[ns_pos])) {
            if (!append_text_node(e, stack[sp - 1].container, "<", 1, is_original)) goto oom;
            i++;
            continue;
        }

        size_t ne_pos = ns_pos;
        while (ne_pos < len && !is_html_ws(src[ne_pos]) && src[ne_pos] != '>' && src[ne_pos] != '/') {
            ne_pos++;
        }
        const char *tag = src + ns_pos;
        size_t tlen = ne_pos - ns_pos;

        if (is_close) {
            size_t gt = ne_pos;
            while (gt < len && src[gt] != '>') gt++;
            i = (gt < len) ? gt + 1 : len;
            for (size_t k = sp; k > 1; k--) {
                RcJsNode *cand = stack[k - 1].node;
                if (cand->name && ascii_ieq(cand->name, cand->name_len, tag, tlen)) {
                    sp = k - 1;
                    break;
                }
            }
            continue;
        }

        /* Implicit closes before opening tags. */
        if (ends_p_tag(tag, tlen)) {
            for (size_t k = sp; k > 1; k--) {
                const char *st = stack[k - 1].node->name;
                size_t sl = stack[k - 1].node->name_len;
                if (ascii_ieq_cstr(st, sl, "p")) {
                    sp = k - 1;
                    break;
                }
                if (ascii_ieq_cstr(st, sl, "table") || ascii_ieq_cstr(st, sl, "template") ||
                    ascii_ieq_cstr(st, sl, "body") || ascii_ieq_cstr(st, sl, "html")) {
                    break;
                }
            }
        }
        if (ascii_ieq_cstr(tag, tlen, "li")) {
            for (size_t k = sp; k > 1; k--) {
                const char *st = stack[k - 1].node->name;
                size_t sl = stack[k - 1].node->name_len;
                if (ascii_ieq_cstr(st, sl, "ul") || ascii_ieq_cstr(st, sl, "ol") || ascii_ieq_cstr(st, sl, "menu")) break;
                if (ascii_ieq_cstr(st, sl, "li")) { sp = k - 1; break; }
            }
        } else if (ascii_ieq_cstr(tag, tlen, "dt") || ascii_ieq_cstr(tag, tlen, "dd")) {
            for (size_t k = sp; k > 1; k--) {
                const char *st = stack[k - 1].node->name;
                size_t sl = stack[k - 1].node->name_len;
                if (ascii_ieq_cstr(st, sl, "dl")) break;
                if (ascii_ieq_cstr(st, sl, "dt") || ascii_ieq_cstr(st, sl, "dd")) { sp = k - 1; break; }
            }
        } else if (ascii_ieq_cstr(tag, tlen, "tr")) {
            for (size_t k = sp; k > 1; k--) {
                const char *st = stack[k - 1].node->name;
                size_t sl = stack[k - 1].node->name_len;
                if (ascii_ieq_cstr(st, sl, "table") || ascii_ieq_cstr(st, sl, "tbody") ||
                    ascii_ieq_cstr(st, sl, "thead") || ascii_ieq_cstr(st, sl, "tfoot")) break;
                if (ascii_ieq_cstr(st, sl, "tr")) { sp = k - 1; break; }
            }
        } else if (ascii_ieq_cstr(tag, tlen, "td") || ascii_ieq_cstr(tag, tlen, "th")) {
            for (size_t k = sp; k > 1; k--) {
                const char *st = stack[k - 1].node->name;
                size_t sl = stack[k - 1].node->name_len;
                if (ascii_ieq_cstr(st, sl, "tr") || ascii_ieq_cstr(st, sl, "table")) break;
                if (ascii_ieq_cstr(st, sl, "td") || ascii_ieq_cstr(st, sl, "th")) { sp = k - 1; break; }
            }
        } else if (ascii_ieq_cstr(tag, tlen, "option")) {
            for (size_t k = sp; k > 1; k--) {
                const char *st = stack[k - 1].node->name;
                size_t sl = stack[k - 1].node->name_len;
                if (ascii_ieq_cstr(st, sl, "select") || ascii_ieq_cstr(st, sl, "datalist")) break;
                if (ascii_ieq_cstr(st, sl, "option")) { sp = k - 1; break; }
            }
        } else if (!is_fragment && ascii_ieq_cstr(tag, tlen, "body")) {
            if (head_el) {
                for (size_t k = sp; k > 1; k--) {
                    if (stack[k - 1].node == head_el) {
                        sp = k - 1;
                        break;
                    }
                }
            }
        }

        /* Document scaffolding for non-fragment HTML. */
        if (!is_fragment) {
            if (!html_el && !ascii_ieq_cstr(tag, tlen, "html")) {
                html_el = node_create_element(e, "html", 4, RC_NS_HTML, is_original);
                if (!html_el) goto oom;
                node_insert_before(root, html_el, NULL);
                stack[sp++] = (RcParseFrame){html_el, html_el, RC_NS_HTML};
            }
            if (html_el && !ascii_ieq_cstr(tag, tlen, "html") &&
                !ascii_ieq_cstr(tag, tlen, "head") && !ascii_ieq_cstr(tag, tlen, "body")) {
                if (!body_el) {
                    if (is_head_meta_tag(tag, tlen)) {
                        if (!head_el) {
                            head_el = node_create_element(e, "head", 4, RC_NS_HTML, is_original);
                            if (!head_el) goto oom;
                            node_insert_before(html_el, head_el, NULL);
                            stack[sp++] = (RcParseFrame){head_el, head_el, RC_NS_HTML};
                        }
                    } else {
                        if (head_el) {
                            for (size_t k = sp; k > 1; k--) {
                                if (stack[k - 1].node == head_el) {
                                    sp = k - 1;
                                    break;
                                }
                            }
                        }
                        body_el = node_create_element(e, "body", 4, RC_NS_HTML, is_original);
                        if (!body_el) goto oom;
                        node_insert_before(html_el, body_el, NULL);
                        stack[sp++] = (RcParseFrame){body_el, body_el, RC_NS_HTML};
                    }
                }
            }
        }

        /* Reuse existing <html>/<head>/<body> if encountered after auto-creation. */
        RcJsNode *el = NULL;
        bool reused_scaffold = false;
        if (!is_fragment) {
            if (ascii_ieq_cstr(tag, tlen, "html") && html_el) {
                el = html_el;
                reused_scaffold = true;
            } else if (ascii_ieq_cstr(tag, tlen, "head") && head_el) {
                el = head_el;
                reused_scaffold = true;
            } else if (ascii_ieq_cstr(tag, tlen, "body") && body_el) {
                el = body_el;
                reused_scaffold = true;
            }
        }

        uint8_t cur_ns = stack[sp - 1].ns;
        if (ascii_ieq_cstr(tag, tlen, "svg")) cur_ns = RC_NS_SVG;
        else if (ascii_ieq_cstr(tag, tlen, "math")) cur_ns = RC_NS_MATHML;
        else if (cur_ns == RC_NS_SVG && ascii_ieq_cstr(tag, tlen, "foreignobject")) cur_ns = RC_NS_HTML;

        if (!el) {
            el = node_create_element(e, tag, tlen, cur_ns, is_original);
            if (!el) goto oom;
            if (!is_fragment) {
                if (ascii_ieq_cstr(tag, tlen, "html")) html_el = el;
                else if (ascii_ieq_cstr(tag, tlen, "head")) head_el = el;
                else if (ascii_ieq_cstr(tag, tlen, "body")) body_el = el;
            }
        }

        /* Parse attributes. */
        size_t pos = ne_pos;
        bool self_close = false;
        while (pos < len) {
            while (pos < len && is_html_ws(src[pos])) pos++;
            if (pos >= len) break;
            if (src[pos] == '>') {
                pos++;
                break;
            }
            if (src[pos] == '/') {
                if (pos + 1 < len && src[pos + 1] == '>') {
                    self_close = true;
                    pos += 2;
                    break;
                }
                pos++;
                continue;
            }
            size_t astart = pos;
            while (pos < len && !is_html_ws(src[pos]) && src[pos] != '=' && src[pos] != '>' && src[pos] != '/') {
                pos++;
            }
            size_t alen = pos - astart;
            while (pos < len && is_html_ws(src[pos])) pos++;
            const char *vptr = "";
            size_t vlen = 0;
            if (pos < len && src[pos] == '=') {
                pos++;
                while (pos < len && is_html_ws(src[pos])) pos++;
                if (pos < len && (src[pos] == '"' || src[pos] == '\'')) {
                    char q = src[pos++];
                    size_t vs = pos;
                    while (pos < len && src[pos] != q) pos++;
                    vptr = src + vs;
                    vlen = pos - vs;
                    if (pos < len && src[pos] == q) pos++;
                } else {
                    size_t vs = pos;
                    while (pos < len && !is_html_ws(src[pos]) && src[pos] != '>') pos++;
                    vptr = src + vs;
                    vlen = pos - vs;
                }
            }
            if (alen > 0) {
                tmp.len = 0;
                if (!decode_entities(vptr, vlen, &tmp)) goto oom;
                if (!node_find_attr(el, src + astart, alen)) {
                    if (!node_set_attr(e, el, src + astart, alen, tmp.data ? tmp.data : "", tmp.len, is_original)) {
                        goto oom;
                    }
                }
            }
        }
        i = pos;

        if (!reused_scaffold) {
            node_insert_before(stack[sp - 1].container, el, NULL);
        }

        bool decode_ent = false;
        if (cur_ns == RC_NS_HTML && is_raw_text_tag(tag, tlen, &decode_ent) && !(cur_ns != RC_NS_HTML && self_close)) {
            size_t raw_start = i;
            size_t raw_end = len;
            for (size_t j = raw_start; j + 2 + tlen <= len; j++) {
                if (src[j] == '<' && src[j + 1] == '/' &&
                    ascii_ieq(src + j + 2, tlen, tag, tlen)) {
                    size_t after = j + 2 + tlen;
                    if (after == len || is_html_ws(src[after]) || src[after] == '>' || src[after] == '/') {
                        raw_end = j;
                        while (after < len && src[after] != '>') after++;
                        i = (after < len) ? after + 1 : len;
                        break;
                    }
                }
            }
            if (raw_end == len) i = len;
            if (raw_end > raw_start) {
                if (decode_ent) {
                    tmp.len = 0;
                    if (!decode_entities(src + raw_start, raw_end - raw_start, &tmp)) goto oom;
                    if (!append_text_node(e, el, tmp.data ? tmp.data : "", tmp.len, is_original)) goto oom;
                } else {
                    if (!append_text_node(e, el, src + raw_start, raw_end - raw_start, is_original)) goto oom;
                }
            }
            continue;
        }

        bool is_void = (cur_ns == RC_NS_HTML && is_void_tag(tag, tlen));
        bool closes_immediately = is_void || (cur_ns != RC_NS_HTML && self_close);
        if (!closes_immediately && sp < RC_MAX_PARSE_DEPTH) {
            RcJsNode *container = el->content ? el->content : el;
            uint8_t child_ns = (cur_ns == RC_NS_SVG && ascii_ieq_cstr(tag, tlen, "foreignobject"))
                                   ? RC_NS_HTML
                                   : cur_ns;
            if (reused_scaffold) {
                bool on_stack = false;
                for (size_t k = 1; k < sp; k++) {
                    if (stack[k].node == el) {
                        sp = k + 1;
                        on_stack = true;
                        break;
                    }
                }
                if (!on_stack) stack[sp++] = (RcParseFrame){el, container, child_ns};
            } else {
                stack[sp++] = (RcParseFrame){el, container, child_ns};
            }
        }
    }

    if (!is_fragment) {
        if (!html_el) {
            html_el = node_create_element(e, "html", 4, RC_NS_HTML, is_original);
            if (!html_el) goto oom;
            node_insert_before(root, html_el, NULL);
        }
        if (!head_el) {
            head_el = node_create_element(e, "head", 4, RC_NS_HTML, is_original);
            if (!head_el) goto oom;
            node_insert_before(html_el, head_el, html_el->first_child);
        }
        if (!body_el) {
            body_el = node_create_element(e, "body", 4, RC_NS_HTML, is_original);
            if (!body_el) goto oom;
            node_insert_before(html_el, body_el, NULL);
        }
    }

    sb_free(&tmp);
    return true;

oom:
    sb_free(&tmp);
    return false;
}

/* ---- HTML serializer ---- */

static bool is_raw_serialize_parent(const RcJsNode *parent) {
    static const char *const tags[] = {
        "script", "style", "xmp", "iframe", "noembed", "noframes", "plaintext", "noscript"
    };
    if (!parent || parent->type != RC_NODE_ELEMENT || !parent->name) return false;
    return tag_in_list(parent->name, parent->name_len, tags, sizeof(tags) / sizeof(tags[0]));
}

static bool append_escaped_text(RcStrBuf *out, const char *s, size_t len) {
    for (size_t i = 0; i < len; i++) {
        switch (s[i]) {
            case '&': if (!sb_append_str(out, "&amp;")) return false; break;
            case '<': if (!sb_append_str(out, "&lt;")) return false; break;
            case '>': if (!sb_append_str(out, "&gt;")) return false; break;
            default: if (!sb_append_c(out, s[i])) return false; break;
        }
    }
    return true;
}

static bool append_escaped_attr(RcStrBuf *out, const char *s, size_t len) {
    for (size_t i = 0; i < len; i++) {
        switch (s[i]) {
            case '&': if (!sb_append_str(out, "&amp;")) return false; break;
            case '"': if (!sb_append_str(out, "&quot;")) return false; break;
            default: if (!sb_append_c(out, s[i])) return false; break;
        }
    }
    return true;
}

static bool serialize_node(const RcJsNode *node, bool with_self, RcStrBuf *out, int depth) {
    if (depth > RC_MAX_DOM_DEPTH) return true;
    if (!with_self) {
        const RcJsNode *src = node->content ? node->content : node;
        for (const RcJsNode *c = src->first_child; c; c = c->next_sibling) {
            if (!serialize_node(c, true, out, depth + 1)) return false;
        }
        return true;
    }
    switch (node->type) {
        case RC_NODE_DOCUMENT:
        case RC_NODE_DOCUMENT_FRAGMENT:
            for (const RcJsNode *c = node->first_child; c; c = c->next_sibling) {
                if (!serialize_node(c, true, out, depth + 1)) return false;
            }
            return true;
        case RC_NODE_DOCUMENT_TYPE:
            return sb_append_str(out, "<!DOCTYPE html>");
        case RC_NODE_COMMENT:
            return sb_append_str(out, "<!--") &&
                   sb_append(out, node->data ? node->data : "", node->data_len) &&
                   sb_append_str(out, "-->");
        case RC_NODE_TEXT:
            if (is_raw_serialize_parent(node->parent)) {
                return sb_append(out, node->data ? node->data : "", node->data_len);
            }
            return append_escaped_text(out, node->data ? node->data : "", node->data_len);
        case RC_NODE_ELEMENT: {
            if (!sb_append_c(out, '<') || !sb_append(out, node->name ? node->name : "", node->name_len)) {
                return false;
            }
            for (size_t i = 0; i < node->attr_count; i++) {
                if (!sb_append_c(out, ' ') ||
                    !sb_append(out, node->attrs[i].name, node->attrs[i].name_len) ||
                    !sb_append_str(out, "=\"") ||
                    !append_escaped_attr(out, node->attrs[i].value, node->attrs[i].value_len) ||
                    !sb_append_c(out, '"')) {
                    return false;
                }
            }
            if (!sb_append_c(out, '>')) return false;
            if (node->ns == RC_NS_HTML && is_void_tag(node->name, node->name_len)) {
                return true;
            }
            const RcJsNode *inner = node->content ? node->content : node;
            for (const RcJsNode *c = inner->first_child; c; c = c->next_sibling) {
                if (!serialize_node(c, true, out, depth + 1)) return false;
            }
            return sb_append_str(out, "</") &&
                   sb_append(out, node->name ? node->name : "", node->name_len) &&
                   sb_append_c(out, '>');
        }
        default:
            return true;
    }
}

/* ---- CSS selector parser & matcher ---- */

static bool engine_expired(RcJsEngine *e);

#define RC_MAX_CSS_SEL_LEN 65536u
#define RC_MAX_CSS_STEPS 65536u

typedef enum {
    SEL_TIMEOUT = -2,
    SEL_ERR = -1,
    SEL_NO = 0,
    SEL_YES = 1
} SelRes;

typedef struct {
    RcJsEngine *eng;
    uint32_t steps;
} CssBudget;

static bool css_budget_tick(CssBudget *b) {
    if (!b) return false;
    b->steps++;
    if (b->steps >= RC_MAX_CSS_STEPS) return true;
    if ((b->steps & 255u) == 0 && b->eng && engine_expired(b->eng)) return true;
    return false;
}

typedef struct {
    const char *s;
    size_t len;
    size_t pos;
    const RcJsNode *scope;
    int depth;
    CssBudget *budget;
    bool timed_out;
} CssCursor;

static void css_ws(CssCursor *c) {
    while (c->pos < c->len && is_html_ws(c->s[c->pos])) c->pos++;
}

static bool css_ident_char(unsigned char ch) {
    return isalnum(ch) || ch == '_' || ch == '-' || ch >= 0x80u;
}

static bool css_parse_ident(CssCursor *c, RcStrBuf *out) {
    out->len = 0;
    size_t start = c->pos;
    size_t checkpoint = start;
    while (c->pos < c->len) {
        if (c->pos - checkpoint >= 256) {
            if (css_budget_tick(c->budget)) {
                c->timed_out = true;
                return false;
            }
            checkpoint = c->pos;
        }
        unsigned char ch = (unsigned char)c->s[c->pos];
        if (ch == '\\') {
            c->pos++;
            if (c->pos >= c->len) return false;
            if (isxdigit((unsigned char)c->s[c->pos])) {
                uint32_t cp = 0;
                int digits = 0;
                while (c->pos < c->len && digits < 6 && isxdigit((unsigned char)c->s[c->pos])) {
                    unsigned char d = (unsigned char)c->s[c->pos++];
                    uint32_t v = (d <= '9') ? (uint32_t)(d - '0') : (uint32_t)(10 + tolower(d) - 'a');
                    cp = cp * 16u + v;
                    digits++;
                }
                if (c->pos < c->len && is_html_ws(c->s[c->pos])) c->pos++;
                if (!sb_append_utf8(out, cp)) return false;
            } else {
                if (!sb_append_c(out, c->s[c->pos++])) return false;
            }
        } else if (css_ident_char(ch)) {
            if (!sb_append_c(out, (char)ch)) return false;
            c->pos++;
        } else {
            break;
        }
    }
    return c->pos > start && out->len > 0;
}

static bool css_parse_string(CssCursor *c, RcStrBuf *out) {
    out->len = 0;
    char q = c->s[c->pos++];
    while (c->pos < c->len) {
        char ch = c->s[c->pos++];
        if (ch == q) return true;
        if (ch == '\\') {
            if (c->pos >= c->len) return false;
            if (!sb_append_c(out, c->s[c->pos++])) return false;
        } else {
            if (!sb_append_c(out, ch)) return false;
        }
    }
    return false;
}

/* Forward declaration for recursive pseudo-classes (:not, :is, :where, :has). */
static SelRes css_match_list(const RcJsNode *el, const RcJsNode *scope, const char *sel, size_t len,
                             int depth, CssBudget *budget);

static bool css_find_balanced(CssCursor *c, char open, char close, size_t *out_start, size_t *out_end) {
    (void)open;
    size_t start = c->pos;
    int depth = 1;
    char quote = 0;
    while (c->pos < c->len) {
        char ch = c->s[c->pos++];
        if (quote) {
            if (ch == '\\' && c->pos < c->len) c->pos++;
            else if (ch == quote) quote = 0;
        } else if (ch == '"' || ch == '\'') {
            quote = ch;
        } else if (ch == '(' || ch == '[') {
            depth++;
        } else if (ch == close || ch == ')' || ch == ']') {
            depth--;
            if (depth == 0) {
                *out_start = start;
                *out_end = c->pos - 1;
                return true;
            }
        }
    }
    return false;
}

static bool parse_nth_int(const char *s, int64_t *out) {
    if (!s || (*s != '+' && *s != '-' && !isdigit((unsigned char)*s))) return false;
    errno = 0;
    char *end = NULL;
    long long v = strtoll(s, &end, 10);
    if (!end || *end != '\0') return false;
    // Clamp to 32-bit range so subsequent int64_t arithmetic cannot overflow.
    if (errno == ERANGE || v > INT32_MAX || v < INT32_MIN) {
        v = (v < 0) ? INT32_MIN : INT32_MAX;
    }
    *out = (int64_t)v;
    return true;
}

static bool parse_an_b(const char *expr, size_t len, int64_t *out_a, int64_t *out_b) {
    char buf[64];
    size_t blen = 0;
    for (size_t i = 0; i < len; i++) {
        if (!is_html_ws(expr[i])) {
            if (blen + 1 >= sizeof(buf)) return false;
            buf[blen++] = (char)tolower((unsigned char)expr[i]);
        }
    }
    buf[blen] = '\0';
    if (blen == 0) return false;
    if (strcmp(buf, "odd") == 0) {
        *out_a = 2;
        *out_b = 1;
        return true;
    }
    if (strcmp(buf, "even") == 0) {
        *out_a = 2;
        *out_b = 0;
        return true;
    }
    char *nptr = strchr(buf, 'n');
    if (!nptr) {
        *out_a = 0;
        return parse_nth_int(buf, out_b);
    }
    *nptr = '\0';
    if (buf[0] == '\0' || strcmp(buf, "+") == 0) *out_a = 1;
    else if (strcmp(buf, "-") == 0) *out_a = -1;
    else if (!parse_nth_int(buf, out_a)) return false;
    const char *bpart = nptr + 1;
    if (bpart[0] == '\0') {
        *out_b = 0;
        return true;
    }
    return parse_nth_int(bpart, out_b);
}

static bool match_nth(int index, int64_t a, int64_t b) {
    if (a == 0) return (int64_t)index == b;
    int64_t diff = (int64_t)index - b;
    if (diff == 0) return true;
    if ((diff > 0) != (a > 0)) return false;
    return (diff % a) == 0;
}

static int element_child_index(const RcJsNode *el, bool from_end, bool same_type) {
    if (!el->parent) return 0;
    int idx = 1;
    const RcJsNode *cur = from_end ? el->next_sibling : el->prev_sibling;
    while (cur) {
        if (cur->type == RC_NODE_ELEMENT &&
            (!same_type || (cur->name && el->name && ascii_ieq(cur->name, cur->name_len, el->name, el->name_len)))) {
            idx++;
        }
        cur = from_end ? cur->next_sibling : cur->prev_sibling;
    }
    return idx;
}

static bool attr_contains_word(const char *hay, size_t hlen, const char *word, size_t wlen) {
    if (wlen == 0) return false;
    size_t i = 0;
    while (i < hlen) {
        while (i < hlen && is_html_ws(hay[i])) i++;
        size_t s = i;
        while (i < hlen && !is_html_ws(hay[i])) i++;
        if (i - s == wlen && memcmp(hay + s, word, wlen) == 0) return true;
    }
    return false;
}

static SelRes css_match_simple(const RcJsNode *el, CssCursor *c) {
    if (css_budget_tick(c->budget)) return SEL_TIMEOUT;
    if (c->pos >= c->len) return SEL_ERR;
    char ch = c->s[c->pos];
    RcStrBuf tmp = {0};
    RcStrBuf val = {0};
    SelRes res = SEL_NO;

    if (ch == '*') {
        c->pos++;
        return el ? SEL_YES : SEL_NO;
    }

    if (ch == '#' || ch == '.') {
        c->pos++;
        if (!css_parse_ident(c, &tmp)) goto err;
        if (!el) goto done;
        if (ch == '#') {
            const RcJsAttr *a = node_find_attr(el, "id", 2);
            res = (a && a->value_len == tmp.len && memcmp(a->value, tmp.data, tmp.len) == 0) ? SEL_YES : SEL_NO;
        } else {
            const RcJsAttr *a = node_find_attr(el, "class", 5);
            res = (a && attr_contains_word(a->value, a->value_len, tmp.data, tmp.len)) ? SEL_YES : SEL_NO;
        }
        goto done;
    }

    if (ch == '[') {
        c->pos++;
        css_ws(c);
        if (!css_parse_ident(c, &tmp)) goto err;
        css_ws(c);
        if (c->pos >= c->len) goto err;
        if (c->s[c->pos] == ']') {
            c->pos++;
            res = (el && node_find_attr(el, tmp.data, tmp.len) != NULL) ? SEL_YES : SEL_NO;
            goto done;
        }
        char op = c->s[c->pos++];
        if (op == '=') {
            /* exact */
        } else if (op == '~' || op == '|' || op == '^' || op == '$' || op == '*') {
            if (c->pos >= c->len || c->s[c->pos] != '=') goto err;
            c->pos++;
        } else {
            goto err;
        }
        css_ws(c);
        if (c->pos >= c->len) goto err;
        if (c->s[c->pos] == '"' || c->s[c->pos] == '\'') {
            if (!css_parse_string(c, &val)) goto err;
        } else {
            if (!css_parse_ident(c, &val)) goto err;
        }
        css_ws(c);
        bool ci = false;
        if (c->pos < c->len && (c->s[c->pos] == 'i' || c->s[c->pos] == 'I' || c->s[c->pos] == 's' || c->s[c->pos] == 'S')) {
            ci = (c->s[c->pos] == 'i' || c->s[c->pos] == 'I');
            c->pos++;
            css_ws(c);
        }
        if (c->pos >= c->len || c->s[c->pos] != ']') goto err;
        c->pos++;
        if (!el) goto done;
        const RcJsAttr *a = node_find_attr(el, tmp.data, tmp.len);
        if (!a) {
            res = SEL_NO;
            goto done;
        }
        const char *av = a->value;
        size_t al = a->value_len;
        const char *wv = val.data ? val.data : "";
        size_t wl = val.len;
        bool matched = false;
        if (op == '=') {
            matched = ci ? ascii_ieq(av, al, wv, wl) : (al == wl && memcmp(av, wv, al) == 0);
        } else if (op == '~') {
            matched = attr_contains_word(av, al, wv, wl);
        } else if (op == '|') {
            matched = (al == wl && (ci ? ascii_ieq(av, al, wv, wl) : memcmp(av, wv, al) == 0)) ||
                      (al > wl && av[wl] == '-' && (ci ? ascii_ieq(av, wl, wv, wl) : memcmp(av, wv, wl) == 0));
        } else if (op == '^') {
            matched = wl > 0 && al >= wl && (ci ? ascii_ieq(av, wl, wv, wl) : memcmp(av, wv, wl) == 0);
        } else if (op == '$') {
            matched = wl > 0 && al >= wl && (ci ? ascii_ieq(av + al - wl, wl, wv, wl) : memcmp(av + al - wl, wv, wl) == 0);
        } else if (op == '*') {
            if (wl > 0 && al >= wl) {
                for (size_t k = 0; k <= al - wl; k++) {
                    if (ci ? ascii_ieq(av + k, wl, wv, wl) : (memcmp(av + k, wv, wl) == 0)) {
                        matched = true;
                        break;
                    }
                }
            }
        }
        res = matched ? SEL_YES : SEL_NO;
        goto done;
    }

    if (ch == ':') {
        c->pos++;
        if (c->pos < c->len && c->s[c->pos] == ':') goto err;
        if (!css_parse_ident(c, &tmp)) goto err;
        if (c->pos < c->len && c->s[c->pos] == '(') {
            c->pos++;
            size_t astart = 0, aend = 0;
            if (!css_find_balanced(c, '(', ')', &astart, &aend)) goto err;
            const char *arg = c->s + astart;
            size_t alen = aend - astart;
            if (ascii_ieq_cstr(tmp.data, tmp.len, "not")) {
                SelRes inner = css_match_list(el, c->scope, arg, alen, c->depth + 1, c->budget);
                if (inner == SEL_ERR) goto err;
                if (inner == SEL_TIMEOUT) {
                    res = SEL_TIMEOUT;
                    goto done;
                }
                res = el ? (inner == SEL_YES ? SEL_NO : SEL_YES) : SEL_NO;
            } else if (ascii_ieq_cstr(tmp.data, tmp.len, "is") ||
                       ascii_ieq_cstr(tmp.data, tmp.len, "where")) {
                SelRes inner = css_match_list(el, c->scope, arg, alen, c->depth + 1, c->budget);
                if (inner == SEL_ERR) goto err;
                if (inner == SEL_TIMEOUT) {
                    res = SEL_TIMEOUT;
                    goto done;
                }
                res = el ? inner : SEL_NO;
            } else if (ascii_ieq_cstr(tmp.data, tmp.len, "has")) {
                /* Validate syntax first even if el == NULL. */
                bool direct_child = false;
                size_t p = 0;
                while (p < alen && is_html_ws(arg[p])) p++;
                if (p < alen && arg[p] == '>') {
                    direct_child = true;
                    p++;
                }
                SelRes syntax = css_match_list(NULL, el, arg + p, alen - p, c->depth + 1, NULL);
                if (syntax == SEL_ERR) goto err;
                res = SEL_NO;
                if (el) {
                    for (const RcJsNode *d = el->first_child; d;) {
                        if (css_budget_tick(c->budget)) {
                            res = SEL_TIMEOUT;
                            goto done;
                        }
                        if (d->type == RC_NODE_ELEMENT &&
                            (!direct_child || d->parent == el)) {
                            SelRes hr = css_match_list(d, el, arg + p, alen - p, c->depth + 1, c->budget);
                            if (hr == SEL_TIMEOUT) {
                                res = SEL_TIMEOUT;
                                goto done;
                            }
                            if (hr == SEL_YES) {
                                res = SEL_YES;
                                break;
                            }
                        }
                        if (direct_child) d = d->next_sibling;
                        else d = node_following(d, el);
                    }
                }
            } else if (ascii_ieq_cstr(tmp.data, tmp.len, "nth-child") ||
                       ascii_ieq_cstr(tmp.data, tmp.len, "nth-last-child")) {
                int64_t a = 0, b = 0;
                if (!parse_an_b(arg, alen, &a, &b)) goto err;
                if (el && el->parent && el->parent->type != RC_NODE_DOCUMENT) {
                    bool from_end = ascii_ieq_cstr(tmp.data, tmp.len, "nth-last-child");
                    res = match_nth(element_child_index(el, from_end, false), a, b) ? SEL_YES : SEL_NO;
                }
            } else if (ascii_ieq_cstr(tmp.data, tmp.len, "nth-of-type") ||
                       ascii_ieq_cstr(tmp.data, tmp.len, "nth-last-of-type")) {
                int64_t a = 0, b = 0;
                if (!parse_an_b(arg, alen, &a, &b)) goto err;
                if (el && el->parent && el->parent->type != RC_NODE_DOCUMENT) {
                    bool from_end = ascii_ieq_cstr(tmp.data, tmp.len, "nth-last-of-type");
                    res = match_nth(element_child_index(el, from_end, true), a, b) ? SEL_YES : SEL_NO;
                }
            } else {
                goto err;
            }
            goto done;
        }
        if (ascii_ieq_cstr(tmp.data, tmp.len, "first-child")) {
            res = (el && el->parent && el->parent->type != RC_NODE_DOCUMENT &&
                   element_child_index(el, false, false) == 1) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "last-child")) {
            res = (el && el->parent && el->parent->type != RC_NODE_DOCUMENT &&
                   element_child_index(el, true, false) == 1) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "only-child")) {
            res = (el && el->parent && el->parent->type != RC_NODE_DOCUMENT &&
                   element_child_index(el, false, false) == 1 &&
                   element_child_index(el, true, false) == 1) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "first-of-type")) {
            res = (el && el->parent && el->parent->type != RC_NODE_DOCUMENT &&
                   element_child_index(el, false, true) == 1) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "last-of-type")) {
            res = (el && el->parent && el->parent->type != RC_NODE_DOCUMENT &&
                   element_child_index(el, true, true) == 1) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "only-of-type")) {
            res = (el && el->parent && el->parent->type != RC_NODE_DOCUMENT &&
                   element_child_index(el, false, true) == 1 &&
                   element_child_index(el, true, true) == 1) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "empty")) {
            if (el) {
                bool has_content = false;
                for (const RcJsNode *k = el->first_child; k; k = k->next_sibling) {
                    if (k->type == RC_NODE_ELEMENT || (k->type == RC_NODE_TEXT && k->data_len > 0)) {
                        has_content = true;
                        break;
                    }
                }
                res = has_content ? SEL_NO : SEL_YES;
            }
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "root")) {
            res = (el && el->parent && el->parent->type == RC_NODE_DOCUMENT) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "scope")) {
            if (el) {
                if (c->scope && c->scope->type == RC_NODE_ELEMENT) res = (el == c->scope) ? SEL_YES : SEL_NO;
                else res = (el->parent && el->parent->type == RC_NODE_DOCUMENT) ? SEL_YES : SEL_NO;
            }
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "checked")) {
            res = (el && node_find_attr(el, "checked", 7) != NULL) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "disabled")) {
            res = (el && node_find_attr(el, "disabled", 8) != NULL) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "enabled")) {
            res = (el && node_find_attr(el, "disabled", 8) == NULL) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "required")) {
            res = (el && node_find_attr(el, "required", 8) != NULL) ? SEL_YES : SEL_NO;
        } else if (ascii_ieq_cstr(tmp.data, tmp.len, "optional")) {
            res = (el && node_find_attr(el, "required", 8) == NULL) ? SEL_YES : SEL_NO;
        } else {
            goto err;
        }
        goto done;
    }

    if (!css_parse_ident(c, &tmp)) goto err;
    if (el && el->name) {
        res = (el->ns == RC_NS_HTML)
                  ? (ascii_ieq(el->name, el->name_len, tmp.data, tmp.len) ? SEL_YES : SEL_NO)
                  : (el->name_len == tmp.len && memcmp(el->name, tmp.data, tmp.len) == 0 ? SEL_YES : SEL_NO);
    }

done:
    sb_free(&tmp);
    sb_free(&val);
    return res;

err:
    sb_free(&tmp);
    sb_free(&val);
    return c->timed_out ? SEL_TIMEOUT : SEL_ERR;
}

typedef struct {
    size_t start;
    size_t end;
    char combinator; /* 0 for rightmost, or ' ', '>', '+', '~' */
} CssPart;

static SelRes css_match_compound(const RcJsNode *el, const RcJsNode *scope, const char *s, size_t len,
                                 int depth, CssBudget *budget) {
    if (depth >= RC_MAX_CSS_DEPTH) return SEL_NO;
    CssCursor c = {s, len, 0, scope, depth, budget, false};
    if (len == 0) return SEL_ERR;
    SelRes all = SEL_YES;
    while (c.pos < c.len) {
        SelRes r = css_match_simple(el, &c);
        if (r == SEL_ERR || r == SEL_TIMEOUT) return r;
        if (r == SEL_NO) all = SEL_NO;
    }
    return el ? all : SEL_NO;
}

static SelRes css_match_parts(const RcJsNode *el, const RcJsNode *scope, const CssPart *parts,
                              size_t count, const char *s, int depth, CssBudget *budget) {
    if (count == 0) return SEL_ERR;
    if (css_budget_tick(budget)) return SEL_TIMEOUT;
    const CssPart *p = &parts[count - 1];
    SelRes self_r = css_match_compound(el, scope, s + p->start, p->end - p->start, depth, budget);
    if (self_r != SEL_YES) return self_r;
    if (count == 1) return SEL_YES;

    char comb = p->combinator;
    if (comb == '>') {
        const RcJsNode *par = el->parent;
        if (!par || par->type != RC_NODE_ELEMENT) return SEL_NO;
        return css_match_parts(par, scope, parts, count - 1, s, depth, budget);
    }
    if (comb == ' ') {
        for (const RcJsNode *par = el->parent; par && par->type == RC_NODE_ELEMENT; par = par->parent) {
            SelRes r = css_match_parts(par, scope, parts, count - 1, s, depth, budget);
            if (r != SEL_NO) return r;
        }
        return SEL_NO;
    }
    if (comb == '+') {
        const RcJsNode *sib = el->prev_sibling;
        while (sib && sib->type != RC_NODE_ELEMENT) sib = sib->prev_sibling;
        if (!sib) return SEL_NO;
        return css_match_parts(sib, scope, parts, count - 1, s, depth, budget);
    }
    if (comb == '~') {
        for (const RcJsNode *sib = el->prev_sibling; sib; sib = sib->prev_sibling) {
            if (sib->type == RC_NODE_ELEMENT) {
                SelRes r = css_match_parts(sib, scope, parts, count - 1, s, depth, budget);
                if (r != SEL_NO) return r;
            }
        }
        return SEL_NO;
    }
    return SEL_ERR;
}

static SelRes css_match_complex(const RcJsNode *el, const RcJsNode *scope, const char *s, size_t len,
                                int depth, CssBudget *budget) {
    if (depth >= RC_MAX_CSS_DEPTH) return SEL_NO;
    CssPart parts[64];
    size_t count = 0;
    size_t i = 0;
    while (i < len && is_html_ws(s[i])) i++;
    while (len > i && is_html_ws(s[len - 1])) len--;
    if (i >= len) return SEL_ERR;

    char next_comb = 0;
    while (i < len) {
        if (count >= 64) return SEL_ERR;
        size_t start = i;
        int paren = 0;
        int bracket = 0;
        char quote = 0;
        while (i < len) {
            char ch = s[i];
            if (quote) {
                if (ch == '\\' && i + 1 < len) i++;
                else if (ch == quote) quote = 0;
            } else if (ch == '"' || ch == '\'') {
                quote = ch;
            } else if (ch == '\\' && i + 1 < len) {
                i++;
            } else if (ch == '(') {
                paren++;
            } else if (ch == ')') {
                if (paren == 0) return SEL_ERR;
                paren--;
            } else if (ch == '[') {
                bracket++;
            } else if (ch == ']') {
                if (bracket == 0) return SEL_ERR;
                bracket--;
            } else if (paren == 0 && bracket == 0 &&
                       (is_html_ws(ch) || ch == '>' || ch == '+' || ch == '~')) {
                break;
            }
            i++;
        }
        if (quote || paren != 0 || bracket != 0 || i == start) return SEL_ERR;
        parts[count].start = start;
        parts[count].end = i;
        parts[count].combinator = next_comb;
        /* Validate each compound part even when el == NULL. */
        if (css_match_compound(NULL, scope, s + start, i - start, depth, NULL) == SEL_ERR) return SEL_ERR;
        count++;

        if (i >= len) break;
        bool had_ws = false;
        while (i < len && is_html_ws(s[i])) {
            had_ws = true;
            i++;
        }
        if (i >= len) break;
        if (s[i] == '>' || s[i] == '+' || s[i] == '~') {
            next_comb = s[i++];
            while (i < len && is_html_ws(s[i])) i++;
            if (i >= len) return SEL_ERR;
        } else if (had_ws) {
            next_comb = ' ';
        } else {
            return SEL_ERR;
        }
    }
    if (!el) return SEL_NO;
    return css_match_parts(el, scope, parts, count, s, depth, budget);
}

static SelRes css_match_list(const RcJsNode *el, const RcJsNode *scope, const char *sel, size_t len,
                             int depth, CssBudget *budget) {
    if (depth >= RC_MAX_CSS_DEPTH) return SEL_NO;
    size_t i = 0;
    size_t start = 0;
    int paren = 0;
    int bracket = 0;
    char quote = 0;
    bool any = false;
    while (i <= len) {
        bool at_sep = (i == len) || (!quote && paren == 0 && bracket == 0 && sel[i] == ',');
        if (at_sep) {
            SelRes r = css_match_complex(el, scope, sel + start, i - start, depth, budget);
            if (r == SEL_ERR || r == SEL_TIMEOUT) return r;
            if (r == SEL_YES) any = true;
            start = i + 1;
            i++;
            continue;
        }
        char ch = sel[i];
        if (quote) {
            if (ch == '\\' && i + 1 < len) i++;
            else if (ch == quote) quote = 0;
        } else if (ch == '"' || ch == '\'') {
            quote = ch;
        } else if (ch == '\\' && i + 1 < len) {
            i++;
        } else if (ch == '(') {
            paren++;
        } else if (ch == ')') {
            if (paren == 0) return SEL_ERR;
            paren--;
        } else if (ch == '[') {
            bracket++;
        } else if (ch == ']') {
            if (bracket == 0) return SEL_ERR;
            bracket--;
        }
        i++;
    }
    if (quote || paren != 0 || bracket != 0) return SEL_ERR;
    return any ? SEL_YES : SEL_NO;
}

/* ---- QuickJS engine helpers ---- */

static int64_t rc_realtime_clock(void *opaque) {
    const RcJsEngine *e = (const RcJsEngine *)opaque;
    return unix_ns() + (int64_t)e->virtual_ms * 1000000LL;
}

static int64_t rc_monotonic_clock(void *opaque) {
    const RcJsEngine *e = (const RcJsEngine *)opaque;
    return monotonic_ns() + (int64_t)e->virtual_ms * 1000000LL;
}

static bool engine_expired(RcJsEngine *e) {
    if (!e->timed_out && monotonic_ns() >= e->deadline_ns) {
        e->timed_out = 1;
    }
    return e->timed_out != 0;
}

static int rc_interrupt_cb(JSContext *ctx, void *opaque) {
    (void)ctx;
    RcJsEngine *e = (RcJsEngine *)opaque;
    return engine_expired(e) ? 1 : 0;
}

static void note_oom(RcJsEngine *e, JSContext *ctx, JSValueConst exc) {
    if (JS_IsNull(exc)) {
        e->out_of_memory = 1;
        return;
    }
    if (!JS_IsError(exc)) return;
    JSValue prop = JS_GetPropertyStr(ctx, exc, "message");
    if (JS_IsException(prop)) {
        JS_FreeValue(ctx, JS_GetException(ctx));
        return;
    }
    size_t len = 0;
    const char *msg = JS_ToCStringLen2(ctx, &len, prop, false);
    JS_FreeValue(ctx, prop);
    if (!msg) {
        JS_FreeValue(ctx, JS_GetException(ctx));
        return;
    }
    if (len == 13 && memcmp(msg, "out of memory", 13) == 0) {
        e->out_of_memory = 1;
    }
    JS_FreeCString(ctx, msg);
}

static void rc_promise_rejected(JSContext *ctx, JSValueConst promise, JSValueConst reason,
                                bool is_handled, void *opaque) {
    RcJsEngine *e = (RcJsEngine *)opaque;
    if (is_handled) {
        for (size_t i = e->rej_count; i > 0; i--) {
            if (JS_VALUE_GET_PTR(e->rejections[i - 1].promise) == JS_VALUE_GET_PTR(promise)) {
                JS_FreeValue(ctx, e->rejections[i - 1].promise);
                JS_FreeValue(ctx, e->rejections[i - 1].reason);
                if (i < e->rej_count) {
                    memmove(&e->rejections[i - 1], &e->rejections[i],
                            (e->rej_count - i) * sizeof(RcRejection));
                }
                e->rej_count--;
                return;
            }
        }
        return;
    }
    note_oom(e, ctx, reason);
    if (e->rej_count == e->rej_cap) {
        size_t ncap = e->rej_cap ? e->rej_cap * 2 : 8;
        RcRejection *nr = (RcRejection *)realloc(e->rejections, ncap * sizeof(RcRejection));
        if (!nr) {
            e->out_of_memory = 1;
            return;
        }
        e->rejections = nr;
        e->rej_cap = ncap;
    }
    e->rejections[e->rej_count].promise = JS_DupValue(ctx, promise);
    e->rejections[e->rej_count].reason = JS_DupValue(ctx, reason);
    e->rej_count++;
}

static bool is_deliberate_error(JSContext *ctx, JSValueConst exc) {
    if (JS_IsNull(exc) || JS_IsUndefined(exc)) return false;
    JSValue skipped = JS_GetPropertyStr(ctx, exc, "rcSkipped");
    JSValue name_prop = JS_GetPropertyStr(ctx, exc, "name");
    if (JS_IsException(skipped) || JS_IsException(name_prop)) {
        JS_FreeValue(ctx, JS_GetException(ctx));
        JS_FreeValue(ctx, skipped);
        JS_FreeValue(ctx, name_prop);
        return false;
    }
    int is_skip = JS_ToBool(ctx, skipped);
    JS_FreeValue(ctx, skipped);
    if (is_skip == 1) {
        JS_FreeValue(ctx, name_prop);
        return true;
    }
    size_t len = 0;
    const char *name = JS_ToCStringLen2(ctx, &len, name_prop, false);
    JS_FreeValue(ctx, name_prop);
    if (!name) {
        JS_FreeValue(ctx, JS_GetException(ctx));
        return false;
    }
    bool abort_err = (len == 10 && memcmp(name, "AbortError", 10) == 0);
    JS_FreeCString(ctx, name);
    return abort_err;
}

static bool only_calls_missing(const char *code, size_t code_len, const char *msg, size_t msg_len) {
    const char *pfx = "ReferenceError: ";
    const char *sfx = " is not defined";
    size_t plen = strlen(pfx), slen = strlen(sfx);
    if (msg_len <= plen + slen) return false;
    if (memcmp(msg, pfx, plen) != 0 || memcmp(msg + msg_len - slen, sfx, slen) != 0) return false;
    const char *missing = msg + plen;
    size_t mlen = msg_len - plen - slen;
    if (mlen == 0 || isupper((unsigned char)missing[0])) return false;

    static const char *const banned[] = {"document", "window", "location", "HTML", "`"};
    for (size_t i = 0; i < sizeof(banned) / sizeof(banned[0]); i++) {
        size_t blen = strlen(banned[i]);
        if (code_len >= blen) {
            for (size_t j = 0; j <= code_len - blen; j++) {
                if (memcmp(code + j, banned[i], blen) == 0) return false;
            }
        }
    }

    for (size_t i = 0; i < code_len; i++) {
        if (code[i] != '(') continue;
        size_t end = i;
        while (end > 0 && is_html_ws(code[end - 1])) end--;
        size_t start = end;
        while (start > 0) {
            unsigned char ch = (unsigned char)code[start - 1];
            if (isalnum(ch) || ch == '_' || ch == '$' || ch == '.') start--;
            else break;
        }
        if (start == end) {
            if (end > 0 && (code[end - 1] == ')' || code[end - 1] == ']')) return false;
            continue;
        }
        const char *callee = code + start;
        size_t clen = end - start;
        const char *dot = (const char *)memchr(callee, '.', clen);
        size_t nlen = dot ? (size_t)(dot - callee) : clen;
        bool allowed = (nlen == mlen && memcmp(callee, missing, mlen) == 0) ||
                       (nlen == 8 && memcmp(callee, "function", 8) == 0) ||
                       (nlen == 4 && memcmp(callee, "Date", 4) == 0);
        if (!allowed) return false;
    }
    return true;
}

static void report_value(RcJsEngine *e, JSContext *ctx, JSValueConst exc,
                         const char *code, size_t code_len) {
    e->exceptions++;
    note_oom(e, ctx, exc);
    size_t mlen = 0;
    const char *msg = JS_ToCStringLen2(ctx, &mlen, exc, false);
    if (!msg) {
        JS_FreeValue(ctx, JS_GetException(ctx));
        e->has_fatal = 1;
        return;
    }
    size_t kept = mlen < 200 ? mlen : 200;
    if (!e->first_error) e->first_error = rc_strdup_len(msg, kept);
    if (is_deliberate_error(ctx, exc)) {
        JS_FreeCString(ctx, msg);
        return;
    }
    if (code && only_calls_missing(code, code_len, msg, mlen)) {
        e->missing_calls++;
        JS_FreeCString(ctx, msg);
        return;
    }
    e->has_fatal = 1;
    if (!e->first_fatal) e->first_fatal = rc_strdup_len(msg, kept);
    JS_FreeCString(ctx, msg);
}

static void report_exception(RcJsEngine *e, JSContext *ctx) {
    JSValue exc = JS_GetException(ctx);
    report_value(e, ctx, exc, NULL, 0);
    JS_FreeValue(ctx, exc);
}

static void report_rejections(RcJsEngine *e, JSContext *ctx) {
    while (e->rej_count > 0) {
        size_t count = e->rej_count;
        RcRejection *items = e->rejections;
        e->rejections = NULL;
        e->rej_count = 0;
        e->rej_cap = 0;
        for (size_t i = 0; i < count; i++) {
            report_value(e, ctx, items[i].reason, NULL, 0);
            JS_FreeValue(ctx, items[i].promise);
            JS_FreeValue(ctx, items[i].reason);
        }
        free(items);
    }
}

static JSValue wrap_node(RcJsEngine *e, RcJsNode *node) {
    if (!node) return JS_NULL;
    if (!JS_IsUndefined(node->js_obj)) {
        return JS_DupValue(e->ctx, node->js_obj);
    }
    int proto_idx = RC_PROTO_OTHER;
    if (node->type == RC_NODE_ELEMENT) proto_idx = RC_PROTO_ELEMENT;
    else if (node->type == RC_NODE_TEXT) proto_idx = RC_PROTO_TEXT;
    else if (node->type == RC_NODE_COMMENT) proto_idx = RC_PROTO_COMMENT;
    else if (node->type == RC_NODE_DOCUMENT_FRAGMENT) proto_idx = RC_PROTO_FRAGMENT;

    JSValue proto = e->protos[proto_idx];
    JSValue obj = JS_NewObjectProtoClass(e->ctx, (JS_IsNull(proto) || JS_IsUndefined(proto)) ? JS_NULL : proto,
                                         e->node_class);
    if (JS_IsException(obj)) return JS_EXCEPTION;
    JS_SetOpaque(obj, node);
    node->js_obj = JS_DupValue(e->ctx, obj);
    return obj;
}

static RcJsNode *unwrap_node(RcJsEngine *e, JSValueConst v) {
    RcJsNode *n = (RcJsNode *)JS_GetOpaque(v, e->node_class);
    if (!n) JS_ThrowTypeError(e->ctx, "parameter is not of type 'Node'");
    return n;
}

static RcJsNode *unwrap_element(RcJsEngine *e, JSValueConst v) {
    RcJsNode *n = unwrap_node(e, v);
    if (!n) return NULL;
    if (n->type != RC_NODE_ELEMENT) {
        JS_ThrowTypeError(e->ctx, "parameter is not of type 'Element'");
        return NULL;
    }
    return n;
}

/* ---- Network callback & modules ---- */

typedef enum {
    ASK_OK = 0,
    ASK_SKIPPED = 1,
    ASK_FAILED = 2
} AskStatus;

static AskStatus engine_ask(RcJsEngine *e, const char *method, size_t mlen,
                            const char *url, size_t ulen,
                            const uint8_t *body, size_t blen,
                            uint16_t *out_status, RcStrBuf *out_body,
                            RcStrBuf *out_ct, RcStrBuf *out_url) {
    if (!ascii_istarts_with(url, ulen, "http://") && !ascii_istarts_with(url, ulen, "https://")) {
        e->subrequests_failed++;
        return ASK_FAILED;
    }
    if (rc_js_should_skip_url(url, ulen)) {
        e->scripts_skipped++;
        return ASK_SKIPPED;
    }
    if (!e->opts || !e->opts->fetch_fn || e->subrequests >= e->max_subrequests) {
        e->subrequests_failed++;
        return ASK_FAILED;
    }
    RcJsFetchResp resp;
    memset(&resp, 0, sizeof(resp));
    int64_t before = monotonic_ns();
    int rc = e->opts->fetch_fn(e->opts->fetch_ctx, method, mlen, url, ulen, body, blen, &resp);
    e->deadline_ns += monotonic_ns() - before;

    if (rc != 0 || resp.kind == RC_JS_FETCH_ERROR) {
        if (resp.free_fn) resp.free_fn(e->opts->fetch_ctx, resp.payload);
        e->subrequests++;
        e->subrequests_failed++;
        return ASK_FAILED;
    }
    if (resp.kind == RC_JS_FETCH_SKIPPED) {
        if (resp.free_fn) resp.free_fn(e->opts->fetch_ctx, resp.payload);
        e->scripts_skipped++;
        return ASK_SKIPPED;
    }

    e->subrequests++;
    if (resp.http_status >= 400 || resp.body_len > RC_MAX_SUBRESP_BYTES) {
        if (resp.body_len > RC_MAX_SUBRESP_BYTES) {
            if (resp.free_fn) resp.free_fn(e->opts->fetch_ctx, resp.payload);
            e->subrequests_failed++;
            return ASK_FAILED;
        }
        if (resp.http_status >= 400) e->subrequests_failed++;
    }

    *out_status = resp.http_status ? resp.http_status : 200;
    const uint8_t *bptr = resp.body;
    size_t bl = resp.body_len;
    if (bl >= 3 && bptr[0] == 0xEF && bptr[1] == 0xBB && bptr[2] == 0xBF) {
        bptr += 3;
        bl -= 3;
    }
    bool ok = sanitize_utf8((const char *)bptr, bl, out_body) &&
              sb_append(out_ct, resp.content_type ? resp.content_type : "", resp.content_type_len) &&
              sb_append(out_url, resp.final_url ? resp.final_url : "", resp.final_url_len);
    if (resp.free_fn) resp.free_fn(e->opts->fetch_ctx, resp.payload);
    if (!ok) {
        e->out_of_memory = 1;
        return ASK_FAILED;
    }
    return ASK_OK;
}

static char *rc_normalize_module(JSContext *ctx, const char *base, const char *name, void *opaque) {
    RcJsEngine *e = (RcJsEngine *)opaque;
    JSValue from = JS_NewString(ctx, base ? base : "");
    JSValue spec = JS_NewString(ctx, name ? name : "");
    if (JS_IsException(from) || JS_IsException(spec)) {
        JS_FreeValue(ctx, from);
        JS_FreeValue(ctx, spec);
        return NULL;
    }
    JSValue args[2] = {from, spec};
    JSValue url = JS_Call(ctx, e->resolve_module, JS_UNDEFINED, 2, args);
    JS_FreeValue(ctx, from);
    JS_FreeValue(ctx, spec);
    if (JS_IsException(url)) return NULL;
    size_t len = 0;
    const char *s = JS_ToCStringLen2(ctx, &len, url, false);
    if (!s) {
        JS_FreeValue(ctx, url);
        return NULL;
    }
    char *copy = js_strndup(ctx, s, len);
    JS_FreeCString(ctx, s);
    JS_FreeValue(ctx, url);
    return copy;
}

static JSModuleDef *rc_load_module(JSContext *ctx, const char *name, void *opaque) {
    RcJsEngine *e = (RcJsEngine *)opaque;
    size_t nlen = strlen(name);
    if (engine_expired(e)) {
        JS_ThrowTypeError(ctx, "Failed to fetch dynamically imported module: %s", name);
        return NULL;
    }
    for (size_t i = 0; i < e->mod_count; i++) {
        if (strcmp(e->modules[i], name) == 0) {
            JS_ThrowTypeError(ctx, "Failed to fetch dynamically imported module: %s", name);
            return NULL;
        }
    }
    if (e->mod_count < RC_MAX_MODULES) {
        if (e->mod_count == e->mod_cap) {
            size_t ncap = e->mod_cap ? e->mod_cap * 2 : 16;
            char **nm = (char **)realloc(e->modules, ncap * sizeof(char *));
            if (!nm) {
                e->out_of_memory = 1;
                JS_ThrowOutOfMemory(ctx);
                return NULL;
            }
            e->modules = nm;
            e->mod_cap = ncap;
        }
        char *dup = rc_strdup_len(name, nlen);
        if (!dup) {
            e->out_of_memory = 1;
            JS_ThrowOutOfMemory(ctx);
            return NULL;
        }
        e->modules[e->mod_count++] = dup;
    }

    uint16_t status = 0;
    RcStrBuf body = {0}, ct = {0}, final_url = {0};
    AskStatus ask = engine_ask(e, "GET", 3, name, nlen, NULL, 0, &status, &body, &ct, &final_url);
    sb_free(&ct);
    sb_free(&final_url);
    if (ask != ASK_OK || status >= 400) {
        sb_free(&body);
        if (e->out_of_memory) {
            JS_ThrowOutOfMemory(ctx);
            return NULL;
        }
        JS_ThrowTypeError(ctx, "Failed to fetch dynamically imported module: %s", name);
        if (ask == ASK_SKIPPED) {
            JSValue exc = JS_GetException(ctx);
            JS_SetPropertyStr(ctx, exc, "rcSkipped", JS_TRUE);
            JS_Throw(ctx, exc);
        }
        return NULL;
    }

    e->scripts_executed++;
    JSValue compiled = JS_Eval(ctx, body.data ? body.data : "", body.len, name,
                               JS_EVAL_TYPE_MODULE | JS_EVAL_FLAG_COMPILE_ONLY | JS_EVAL_FLAG_BACKTRACE_BARRIER);
    sb_free(&body);
    if (JS_IsException(compiled)) return NULL;

    JSModuleDef *mod = (JSModuleDef *)JS_VALUE_GET_PTR(compiled);
    JSValue meta = JS_GetImportMeta(ctx, mod);
    if (!JS_IsException(meta)) {
        JS_SetPropertyStr(ctx, meta, "url", JS_NewStringLen(ctx, name, nlen));
        JS_FreeValue(ctx, meta);
    } else {
        JS_FreeValue(ctx, JS_GetException(ctx));
    }
    JS_FreeValue(ctx, compiled);
    return mod;
}

/* ---- Native callbacks exposed as `N` to JS prelude ---- */

static JSValue nat_protos(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    if (e->protos_installed) return JS_UNDEFINED;
    e->protos_installed = 1;
    for (uint32_t i = 0; i < RC_PROTO_COUNT; i++) {
        e->protos[i] = JS_GetPropertyUint32(ctx, argv[0], i);
        if (JS_IsException(e->protos[i])) {
            e->protos[i] = JS_UNDEFINED;
            return JS_EXCEPTION;
        }
    }
    return JS_UNDEFINED;
}

static JSValue nat_type(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    return JS_NewInt32(ctx, n->type);
}

static JSValue nat_name(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    if (n->type != RC_NODE_ELEMENT || !n->name) return JS_NewStringLen(ctx, "", 0);
    return JS_NewStringLen(ctx, n->name, n->name_len);
}

static JSValue nat_ns(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    if (n->ns == RC_NS_SVG) return JS_NewString(ctx, "http://www.w3.org/2000/svg");
    if (n->ns == RC_NS_MATHML) return JS_NewString(ctx, "http://www.w3.org/1998/Math/MathML");
    return JS_NewString(ctx, "http://www.w3.org/1999/xhtml");
}

static JSValue nat_link(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    int32_t way = 0;
    if (JS_ToInt32(ctx, &way, argv[1]) != 0) return JS_EXCEPTION;
    RcJsNode *target = NULL;
    switch (way) {
        case 0: target = n->parent; break;
        case 1: target = n->first_child; break;
        case 2: target = n->last_child; break;
        case 3: target = n->next_sibling; break;
        default: target = n->prev_sibling; break;
    }
    return wrap_node(e, target);
}

static JSValue nat_data(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    if (n->type == RC_NODE_TEXT || n->type == RC_NODE_COMMENT) {
        return JS_NewStringLen(ctx, n->data ? n->data : "", n->data_len);
    }
    return JS_NULL;
}

static JSValue nat_set_data(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    if (n->type != RC_NODE_TEXT && n->type != RC_NODE_COMMENT) return JS_UNDEFINED;
    size_t vlen = 0;
    const char *v = JS_ToCStringLen2(ctx, &vlen, argv[1], false);
    if (!v) return JS_EXCEPTION;
    if (!engine_charge(e, vlen)) {
        JS_FreeCString(ctx, v);
        return JS_ThrowOutOfMemory(ctx);
    }
    char *copy = rc_strdup_len(v, vlen);
    JS_FreeCString(ctx, v);
    if (!copy) {
        e->out_of_memory = 1;
        return JS_ThrowOutOfMemory(ctx);
    }
    free(n->data);
    n->data = copy;
    n->data_len = vlen;
    n->is_original = 0;
    return JS_UNDEFINED;
}

static JSValue nat_text_of(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *root = unwrap_node(e, argv[0]);
    if (!root) return JS_EXCEPTION;
    RcStrBuf sb = {0};
    for (RcJsNode *n = node_following(root, root); n; n = node_following(n, root)) {
        if (n->type == RC_NODE_TEXT && n->data_len > 0) {
            if (!sb_append(&sb, n->data, n->data_len)) {
                sb_free(&sb);
                e->out_of_memory = 1;
                return JS_ThrowOutOfMemory(ctx);
            }
        }
    }
    JSValue ret = JS_NewStringLen(ctx, sb.data ? sb.data : "", sb.len);
    sb_free(&sb);
    return ret;
}

static JSValue nat_attr(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *el = unwrap_element(e, argv[0]);
    if (!el) return JS_EXCEPTION;
    size_t nlen = 0;
    const char *name = JS_ToCStringLen2(ctx, &nlen, argv[1], false);
    if (!name) return JS_EXCEPTION;
    const RcJsAttr *a = node_find_attr(el, name, nlen);
    JS_FreeCString(ctx, name);
    if (!a) return JS_NULL;
    return JS_NewStringLen(ctx, a->value, a->value_len);
}

static JSValue nat_set_attr(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *el = unwrap_element(e, argv[0]);
    if (!el) return JS_EXCEPTION;
    size_t nlen = 0;
    const char *name = JS_ToCStringLen2(ctx, &nlen, argv[1], false);
    if (!name) return JS_EXCEPTION;
    bool bad = (nlen == 0);
    for (size_t i = 0; i < nlen && !bad; i++) {
        char c = name[i];
        if (is_html_ws(c) || c == '/' || c == '>' || c == '=' || c == '\0') bad = true;
    }
    if (bad) {
        JS_FreeCString(ctx, name);
        return JS_ThrowDOMException(ctx, "InvalidCharacterError", "invalid attribute name");
    }
    size_t vlen = 0;
    const char *val = JS_ToCStringLen2(ctx, &vlen, argv[2], false);
    if (!val) {
        JS_FreeCString(ctx, name);
        return JS_EXCEPTION;
    }
    bool ok = node_set_attr(e, el, name, nlen, val, vlen, 0);
    JS_FreeCString(ctx, name);
    JS_FreeCString(ctx, val);
    if (!ok) return JS_ThrowOutOfMemory(ctx);
    return JS_UNDEFINED;
}

static JSValue nat_del_attr(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *el = unwrap_element(e, argv[0]);
    if (!el) return JS_EXCEPTION;
    size_t nlen = 0;
    const char *name = JS_ToCStringLen2(ctx, &nlen, argv[1], false);
    if (!name) return JS_EXCEPTION;
    node_remove_attr(el, name, nlen);
    JS_FreeCString(ctx, name);
    return JS_UNDEFINED;
}

static JSValue nat_attrs(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *el = unwrap_element(e, argv[0]);
    if (!el) return JS_EXCEPTION;
    JSValue arr = JS_NewArray(ctx);
    if (JS_IsException(arr)) return JS_EXCEPTION;
    for (size_t i = 0; i < el->attr_count; i++) {
        JSValue k = JS_NewStringLen(ctx, el->attrs[i].name, el->attrs[i].name_len);
        JSValue v = JS_NewStringLen(ctx, el->attrs[i].value, el->attrs[i].value_len);
        if (JS_IsException(k) || JS_IsException(v) ||
            JS_SetPropertyUint32(ctx, arr, (uint32_t)(i * 2), k) < 0 ||
            JS_SetPropertyUint32(ctx, arr, (uint32_t)(i * 2 + 1), v) < 0) {
            JS_FreeValue(ctx, k);
            JS_FreeValue(ctx, v);
            JS_FreeValue(ctx, arr);
            return JS_EXCEPTION;
        }
    }
    return arr;
}

static JSValue nat_create(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t nlen = 0, nslen = 0;
    const char *name = JS_ToCStringLen2(ctx, &nlen, argv[0], false);
    if (!name) return JS_EXCEPTION;
    const char *ns_str = JS_ToCStringLen2(ctx, &nslen, argv[1], false);
    if (!ns_str) {
        JS_FreeCString(ctx, name);
        return JS_EXCEPTION;
    }
    bool bad = (nlen == 0 || !isalpha((unsigned char)name[0]));
    for (size_t i = 0; i < nlen && !bad; i++) {
        char c = name[i];
        if (is_html_ws(c) || c == '/' || c == '>' || c == '<' || c == '\0') bad = true;
    }
    if (bad) {
        JS_FreeCString(ctx, name);
        JS_FreeCString(ctx, ns_str);
        return JS_ThrowDOMException(ctx, "InvalidCharacterError", "invalid element name");
    }
    uint8_t ns = RC_NS_HTML;
    if (nslen > 0) {
        if (strcmp(ns_str, "http://www.w3.org/2000/svg") == 0) ns = RC_NS_SVG;
        else if (strcmp(ns_str, "http://www.w3.org/1998/Math/MathML") == 0) ns = RC_NS_MATHML;
    }
    RcJsNode *el = node_create_element(e, name, nlen, ns, 0);
    JS_FreeCString(ctx, name);
    JS_FreeCString(ctx, ns_str);
    if (!el) return JS_ThrowOutOfMemory(ctx);
    return wrap_node(e, el);
}

static JSValue nat_text(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t len = 0;
    const char *s = JS_ToCStringLen2(ctx, &len, argv[0], false);
    if (!s) return JS_EXCEPTION;
    RcJsNode *n = node_create_data(e, RC_NODE_TEXT, s, len, 0);
    JS_FreeCString(ctx, s);
    if (!n) return JS_ThrowOutOfMemory(ctx);
    return wrap_node(e, n);
}

static JSValue nat_comment(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t len = 0;
    const char *s = JS_ToCStringLen2(ctx, &len, argv[0], false);
    if (!s) return JS_EXCEPTION;
    RcJsNode *n = node_create_data(e, RC_NODE_COMMENT, s, len, 0);
    JS_FreeCString(ctx, s);
    if (!n) return JS_ThrowOutOfMemory(ctx);
    return wrap_node(e, n);
}

static JSValue nat_fragment(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    (void)argv;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = node_alloc(e, RC_NODE_DOCUMENT_FRAGMENT, RC_NS_HTML, 0);
    if (!n) return JS_ThrowOutOfMemory(ctx);
    return wrap_node(e, n);
}

static JSValue nat_content(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    return wrap_node(e, n->content);
}

static size_t node_subtree_depth(const RcJsNode *root) {
    size_t max_d = 1;
    size_t d = 1;
    const RcJsNode *cur = root->first_child;
    if (!cur) return 1;
    d = 2;
    while (cur) {
        if (d > max_d) max_d = d;
        if (cur->first_child) {
            cur = cur->first_child;
            d++;
        } else {
            while (cur && cur != root && !cur->next_sibling) {
                cur = cur->parent;
                d--;
            }
            if (!cur || cur == root) break;
            cur = cur->next_sibling;
        }
    }
    return max_d;
}

static JSValue nat_insert(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *parent = unwrap_node(e, argv[0]);
    if (!parent) return JS_EXCEPTION;
    RcJsNode *node = unwrap_node(e, argv[1]);
    if (!node) return JS_EXCEPTION;
    RcJsNode *ref = (JS_IsNull(argv[2]) || JS_IsUndefined(argv[2])) ? NULL : unwrap_node(e, argv[2]);
    if (!(JS_IsNull(argv[2]) || JS_IsUndefined(argv[2])) && !ref) return JS_EXCEPTION;

    bool is_container = (parent->type == RC_NODE_ELEMENT || parent->type == RC_NODE_DOCUMENT ||
                         parent->type == RC_NODE_DOCUMENT_FRAGMENT);
    if (!is_container || node->type == RC_NODE_DOCUMENT || node_is_within(parent, node)) {
        return JS_ThrowDOMException(ctx, "HierarchyRequestError", "the node cannot be inserted here");
    }
    if (ref) {
        if (ref->parent != parent) {
            return JS_ThrowDOMException(ctx, "NotFoundError", "the reference is not a child of this node");
        }
        if (ref == node) ref = ref->next_sibling;
    }
    size_t parent_depth = 0;
    for (const RcJsNode *p = parent; p; p = p->parent) parent_depth++;
    size_t added_depth = (node->type == RC_NODE_DOCUMENT_FRAGMENT)
                             ? (node_subtree_depth(node) - 1)
                             : node_subtree_depth(node);
    if (added_depth > 0 && parent_depth + added_depth > (size_t)RC_MAX_DOM_DEPTH) {
        return JS_ThrowRangeError(ctx, "maximum DOM depth exceeded");
    }
    if (node->type == RC_NODE_DOCUMENT_FRAGMENT) {
        while (node->first_child) {
            node_insert_before(parent, node->first_child, ref);
        }
    } else {
        node_insert_before(parent, node, ref);
    }
    return JS_UNDEFINED;
}

static JSValue nat_remove(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    if (n->type != RC_NODE_DOCUMENT) node_detach(n);
    return JS_UNDEFINED;
}

static JSValue nat_clone(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    int deep = JS_ToBool(ctx, argv[1]);
    if (deep < 0) return JS_EXCEPTION;
    RcJsNode *copy = node_clone_tree(e, n, deep != 0, 0);
    if (!copy) return JS_ThrowOutOfMemory(ctx);
    return wrap_node(e, copy);
}

static JSValue nat_contains(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *anc = unwrap_node(e, argv[0]);
    if (!anc) return JS_EXCEPTION;
    RcJsNode *other = (RcJsNode *)JS_GetOpaque(argv[1], e->node_class);
    if (!other) return JS_FALSE;
    return JS_NewBool(ctx, node_is_within(other, anc));
}

static JSValue nat_parse(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *context = (RcJsNode *)JS_GetOpaque(argv[0], e->node_class);
    size_t hlen = 0;
    const char *html = JS_ToCStringLen2(ctx, &hlen, argv[1], false);
    if (!html) return JS_EXCEPTION;
    RcJsNode *frag = node_alloc(e, RC_NODE_DOCUMENT_FRAGMENT, context ? context->ns : RC_NS_HTML, 0);
    if (!frag) {
        JS_FreeCString(ctx, html);
        return JS_ThrowOutOfMemory(ctx);
    }
    if (hlen > 0 && !parse_html_into(e, frag, html, hlen, true, 0)) {
        JS_FreeCString(ctx, html);
        return JS_ThrowOutOfMemory(ctx);
    }
    JS_FreeCString(ctx, html);
    return wrap_node(e, frag);
}

static JSValue nat_html(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *n = unwrap_node(e, argv[0]);
    if (!n) return JS_EXCEPTION;
    int with_self = JS_ToBool(ctx, argv[1]);
    if (with_self < 0) return JS_EXCEPTION;
    size_t out_cap = e->memory_limit < RC_MAX_SERIALIZE_BYTES ? e->memory_limit : RC_MAX_SERIALIZE_BYTES;
    RcStrBuf sb = {.max_len = out_cap};
    if (!serialize_node(n, with_self != 0, &sb, 0)) {
        sb_free(&sb);
        e->out_of_memory = 1;
        return JS_ThrowOutOfMemory(ctx);
    }
    JSValue ret = JS_NewStringLen(ctx, sb.data ? sb.data : "", sb.len);
    sb_free(&sb);
    return ret;
}

static JSValue nat_find(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    RcJsNode *root = unwrap_node(e, argv[0]);
    if (!root) return JS_EXCEPTION;
    size_t slen = 0;
    const char *sel = JS_ToCStringLen2(ctx, &slen, argv[1], false);
    if (!sel) return JS_EXCEPTION;
    if (slen > RC_MAX_CSS_SEL_LEN) {
        JS_FreeCString(ctx, sel);
        return JS_ThrowDOMException(ctx, "SyntaxError", "selector too long");
    }
    int32_t mode = 0;
    if (JS_ToInt32(ctx, &mode, argv[2]) != 0) {
        JS_FreeCString(ctx, sel);
        return JS_EXCEPTION;
    }

    if (css_match_list(NULL, root, sel, slen, 0, NULL) == SEL_ERR) {
        JSValue err = JS_ThrowDOMException(ctx, "SyntaxError", "'%s' is not a valid selector", sel);
        JS_FreeCString(ctx, sel);
        return err;
    }

    CssBudget budget = {e, 0};

    if (mode == 2) {
        SelRes r = (root->type == RC_NODE_ELEMENT)
                       ? css_match_list(root, root, sel, slen, 0, &budget)
                       : SEL_NO;
        JS_FreeCString(ctx, sel);
        if (r == SEL_TIMEOUT) return JS_ThrowInternalError(ctx, "interrupted");
        return JS_NewBool(ctx, r == SEL_YES);
    }
    if (mode == 1) {
        for (RcJsNode *n = node_following(root, root); n; n = node_following(n, root)) {
            if (engine_expired(e)) {
                JS_FreeCString(ctx, sel);
                return JS_ThrowInternalError(ctx, "interrupted");
            }
            if (n->type == RC_NODE_ELEMENT) {
                SelRes r = css_match_list(n, root, sel, slen, 0, &budget);
                if (r == SEL_TIMEOUT) {
                    JS_FreeCString(ctx, sel);
                    return JS_ThrowInternalError(ctx, "interrupted");
                }
                if (r == SEL_YES) {
                    JS_FreeCString(ctx, sel);
                    return wrap_node(e, n);
                }
            }
        }
        JS_FreeCString(ctx, sel);
        return JS_NULL;
    }

    JSValue arr = JS_NewArray(ctx);
    if (JS_IsException(arr)) {
        JS_FreeCString(ctx, sel);
        return JS_EXCEPTION;
    }
    uint32_t idx = 0;
    for (RcJsNode *n = node_following(root, root); n; n = node_following(n, root)) {
        if (engine_expired(e)) {
            JS_FreeCString(ctx, sel);
            JS_FreeValue(ctx, arr);
            return JS_ThrowInternalError(ctx, "interrupted");
        }
        if (n->type == RC_NODE_ELEMENT) {
            SelRes r = css_match_list(n, root, sel, slen, 0, &budget);
            if (r == SEL_TIMEOUT) {
                JS_FreeCString(ctx, sel);
                JS_FreeValue(ctx, arr);
                return JS_ThrowInternalError(ctx, "interrupted");
            }
            if (r == SEL_YES) {
                JSValue wrapped = wrap_node(e, n);
                if (JS_IsException(wrapped) || JS_SetPropertyUint32(ctx, arr, idx++, wrapped) < 0) {
                    JS_FreeValue(ctx, wrapped);
                    JS_FreeCString(ctx, sel);
                    JS_FreeValue(ctx, arr);
                    return JS_EXCEPTION;
                }
            }
        }
    }
    JS_FreeCString(ctx, sel);
    return arr;
}

static JSValue nat_by_id(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t ilen = 0;
    const char *id = JS_ToCStringLen2(ctx, &ilen, argv[0], false);
    if (!id) return JS_EXCEPTION;
    if (ilen == 0) {
        JS_FreeCString(ctx, id);
        return JS_NULL;
    }
    for (RcJsNode *n = e->doc->first_child; n; n = node_following(n, e->doc)) {
        if (n->type != RC_NODE_ELEMENT) continue;
        const RcJsAttr *a = node_find_attr(n, "id", 2);
        if (a && a->value_len == ilen && memcmp(a->value, id, ilen) == 0) {
            JS_FreeCString(ctx, id);
            return wrap_node(e, n);
        }
    }
    JS_FreeCString(ctx, id);
    return JS_NULL;
}

static JSValue nat_eval(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t clen = 0;
    const char *code = JS_ToCStringLen2(ctx, &clen, argv[0], false);
    if (!code) return JS_EXCEPTION;
    const char *name = JS_ToCString(ctx, argv[1]);
    if (!name) {
        JS_FreeCString(ctx, code);
        return JS_EXCEPTION;
    }
    e->scripts_executed++;
    JSValue v = JS_Eval(ctx, code, clen, name, JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_BACKTRACE_BARRIER);
    if (JS_IsException(v)) {
        JSValue exc = JS_GetException(ctx);
        report_value(e, ctx, exc, code, clen);
        JS_FreeValue(ctx, exc);
    } else {
        JS_FreeValue(ctx, v);
    }
    JS_FreeCString(ctx, code);
    JS_FreeCString(ctx, name);
    return JS_UNDEFINED;
}

static JSValue nat_eval_module(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t clen = 0;
    const char *code = JS_ToCStringLen2(ctx, &clen, argv[0], false);
    if (!code) return JS_EXCEPTION;
    size_t nlen = 0;
    const char *name = JS_ToCStringLen2(ctx, &nlen, argv[1], false);
    if (!name) {
        JS_FreeCString(ctx, code);
        return JS_EXCEPTION;
    }
    e->scripts_executed++;
    JSValue compiled = JS_Eval(ctx, code, clen, name,
                               JS_EVAL_TYPE_MODULE | JS_EVAL_FLAG_COMPILE_ONLY | JS_EVAL_FLAG_BACKTRACE_BARRIER);
    JS_FreeCString(ctx, code);
    if (JS_IsException(compiled)) {
        JS_FreeCString(ctx, name);
        report_exception(e, ctx);
        return JS_UNDEFINED;
    }
    JSModuleDef *mod = (JSModuleDef *)JS_VALUE_GET_PTR(compiled);
    JSValue meta = JS_GetImportMeta(ctx, mod);
    if (!JS_IsException(meta)) {
        JS_SetPropertyStr(ctx, meta, "url", JS_NewStringLen(ctx, name, nlen));
        JS_FreeValue(ctx, meta);
    } else {
        JS_FreeValue(ctx, JS_GetException(ctx));
    }
    JS_FreeCString(ctx, name);

    JSValue v = JS_EvalFunction(ctx, compiled);
    if (JS_IsException(v)) report_exception(e, ctx);
    else JS_FreeValue(ctx, v);
    return JS_UNDEFINED;
}

static JSValue nat_import_module(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    const char *url = JS_ToCString(ctx, argv[0]);
    if (!url) return JS_EXCEPTION;
    JSValue p = JS_LoadModule(ctx, url, url, JS_UNDEFINED);
    JS_FreeCString(ctx, url);
    return p;
}

static JSValue nat_report(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    report_value(e, ctx, argv[0], NULL, 0);
    return JS_UNDEFINED;
}

static JSValue nat_fetch(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t mlen = 0, ulen = 0, blen = 0;
    const char *method = JS_ToCStringLen2(ctx, &mlen, argv[0], false);
    if (!method) return JS_EXCEPTION;
    const char *url = JS_ToCStringLen2(ctx, &ulen, argv[1], false);
    if (!url) {
        JS_FreeCString(ctx, method);
        return JS_EXCEPTION;
    }
    const char *body = NULL;
    if (!JS_IsNull(argv[2]) && !JS_IsUndefined(argv[2])) {
        body = JS_ToCStringLen2(ctx, &blen, argv[2], false);
        if (!body) {
            JS_FreeCString(ctx, method);
            JS_FreeCString(ctx, url);
            return JS_EXCEPTION;
        }
    }

    uint16_t status = 0;
    RcStrBuf rbody = {0}, rct = {0}, rurl = {0};
    AskStatus ask = engine_ask(e, method, mlen, url, ulen, (const uint8_t *)body, blen,
                               &status, &rbody, &rct, &rurl);
    JS_FreeCString(ctx, method);
    JS_FreeCString(ctx, url);
    if (body) JS_FreeCString(ctx, body);

    if (e->out_of_memory) {
        sb_free(&rbody);
        sb_free(&rct);
        sb_free(&rurl);
        return JS_ThrowOutOfMemory(ctx);
    }
    if (ask == ASK_FAILED) {
        sb_free(&rbody);
        sb_free(&rct);
        sb_free(&rurl);
        return JS_NULL;
    }
    if (ask == ASK_SKIPPED) {
        sb_free(&rbody);
        sb_free(&rct);
        sb_free(&rurl);
        return JS_FALSE;
    }

    JSValue arr = JS_NewArray(ctx);
    if (JS_IsException(arr)) {
        sb_free(&rbody);
        sb_free(&rct);
        sb_free(&rurl);
        return JS_EXCEPTION;
    }
    JS_SetPropertyUint32(ctx, arr, 0, JS_NewInt32(ctx, status));
    JS_SetPropertyUint32(ctx, arr, 1, JS_NewStringLen(ctx, rbody.data ? rbody.data : "", rbody.len));
    JS_SetPropertyUint32(ctx, arr, 2, JS_NewStringLen(ctx, rct.data ? rct.data : "", rct.len));
    JS_SetPropertyUint32(ctx, arr, 3, JS_NewStringLen(ctx, rurl.data ? rurl.data : "", rurl.len));
    sb_free(&rbody);
    sb_free(&rct);
    sb_free(&rurl);
    return arr;
}

static JSValue nat_cookie(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t nlen = 0, llen = 0;
    const char *name = JS_ToCStringLen2(ctx, &nlen, argv[0], false);
    if (!name) return JS_EXCEPTION;
    const char *line = JS_ToCStringLen2(ctx, &llen, argv[1], false);
    if (!line) {
        JS_FreeCString(ctx, name);
        return JS_EXCEPTION;
    }
    bool invalid = (llen > RC_MAX_COOKIE_BYTES);
    for (size_t i = 0; i < llen && !invalid; i++) {
        unsigned char c = (unsigned char)line[i];
        if (c < 0x20u || c == 0x7Fu) invalid = true;
    }
    if (!invalid) {
        size_t idx = e->cookie_count;
        for (size_t i = 0; i < e->cookie_count; i++) {
            if (strcmp(e->cookies[i].name, name) == 0) {
                idx = i;
                break;
            }
        }
        if (idx < RC_MAX_COOKIES) {
            if (idx == e->cookie_count) {
                e->cookies[idx].name = rc_strdup_len(name, nlen);
                e->cookies[idx].line = rc_strdup_len(line, llen);
                if (e->cookies[idx].name && e->cookies[idx].line) {
                    e->cookie_count++;
                } else {
                    free(e->cookies[idx].name);
                    free(e->cookies[idx].line);
                    e->out_of_memory = 1;
                }
            } else {
                char *nl = rc_strdup_len(line, llen);
                if (nl) {
                    free(e->cookies[idx].line);
                    e->cookies[idx].line = nl;
                } else {
                    e->out_of_memory = 1;
                }
            }
        }
    }
    JS_FreeCString(ctx, name);
    JS_FreeCString(ctx, line);
    return e->out_of_memory ? JS_ThrowOutOfMemory(ctx) : JS_UNDEFINED;
}

static JSValue nat_skipped(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    (void)argv;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    e->scripts_skipped++;
    return JS_NULL;
}

static JSValue nat_navigate(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    size_t ulen = 0;
    const char *url = JS_ToCStringLen2(ctx, &ulen, argv[0], false);
    if (!url) return JS_EXCEPTION;
    if (!e->navigation) e->navigation = rc_strdup_len(url, ulen);
    JS_FreeCString(ctx, url);
    return JS_UNDEFINED;
}

static JSValue nat_clock(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    RcJsEngine *e = (RcJsEngine *)JS_GetContextOpaque(ctx);
    double ms = 0.0;
    if (JS_ToFloat64(ctx, &ms, argv[0]) != 0) return JS_EXCEPTION;
    if (ms > 0.0) {
        uint32_t ums = (ms >= (double)UINT32_MAX) ? UINT32_MAX : (uint32_t)ms;
        if (ums > e->virtual_ms) e->virtual_ms = ums;
    }
    return JS_UNDEFINED;
}

static JSValue nat_should_skip_url(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    size_t ulen = 0;
    const char *url = JS_ToCStringLen2(ctx, &ulen, argv[0], false);
    if (!url) return JS_EXCEPTION;
    bool skip = rc_js_should_skip_url(url, ulen);
    JS_FreeCString(ctx, url);
    return JS_NewBool(ctx, skip);
}

typedef struct {
    const char *name;
    int arity;
    JSCFunction *fn;
} RcNativeDef;

static const RcNativeDef RC_NATIVES[] = {
    {"protos", 1, nat_protos},
    {"type", 1, nat_type},
    {"name", 1, nat_name},
    {"ns", 1, nat_ns},
    {"link", 2, nat_link},
    {"data", 1, nat_data},
    {"setData", 2, nat_set_data},
    {"textOf", 1, nat_text_of},
    {"attr", 2, nat_attr},
    {"setAttr", 3, nat_set_attr},
    {"delAttr", 2, nat_del_attr},
    {"attrs", 1, nat_attrs},
    {"create", 2, nat_create},
    {"text", 1, nat_text},
    {"comment", 1, nat_comment},
    {"fragment", 0, nat_fragment},
    {"content", 1, nat_content},
    {"insert", 3, nat_insert},
    {"remove", 1, nat_remove},
    {"clone", 2, nat_clone},
    {"contains", 2, nat_contains},
    {"parse", 2, nat_parse},
    {"html", 2, nat_html},
    {"find", 3, nat_find},
    {"byId", 1, nat_by_id},
    {"eval", 2, nat_eval},
    {"evalModule", 2, nat_eval_module},
    {"importModule", 1, nat_import_module},
    {"report", 1, nat_report},
    {"fetch", 3, nat_fetch},
    {"cookie", 2, nat_cookie},
    {"skipped", 0, nat_skipped},
    {"navigate", 1, nat_navigate},
    {"clock", 1, nat_clock},
    {"shouldSkipUrl", 1, nat_should_skip_url},
};

/* ---- Embedded JS DOM prelude ---- */

static const char *const PRELUDE_PARTS[] = {
    "(function (N, window) {\n"
    "'use strict';\n"
    "const document = N.document;\n"
    "const UP = 0, FIRST = 1, LAST = 2, NEXT = 3, PREV = 4;\n"
    "const noop = () => {};\n"
    "const define = (obj, props) => {\n"
    "  for (const k in props) Object.defineProperty(obj, k, { value: props[k], writable: true, configurable: true });\n"
    "};\n"
    "const accessor = (obj, name, get, set) => Object.defineProperty(obj, name, { get, set, configurable: true, enumerable: true });\n"
    "const camel = s => s.replace(/-([a-z])/g, (_, c) => c.toUpperCase());\n"
    "const kebab = s => s.replace(/[A-Z]/g, c => '-' + c.toLowerCase());\n"
    "const guard = (fn, self, ...args) => { try { return fn.apply(self, args); } catch (e) { N.report(e); } };\n"
    "const listeners = new WeakMap();\n"
    "class EventTarget {\n"
    "  addEventListener(type, fn, opt) {\n"
    "    const self = this ?? window;\n"
    "    if (!fn) return;\n"
    "    let map = listeners.get(self);\n"
    "    if (!map) listeners.set(self, map = Object.create(null));\n"
    "    const list = map[type] ||= [];\n"
    "    if (!list.some(l => l.fn === fn)) list.push({ fn, once: !!(opt && opt.once) });\n"
    "  }\n"
    "  removeEventListener(type, fn) {\n"
    "    const list = listeners.get(this ?? window)?.[type];\n"
    "    const i = list ? list.findIndex(l => l.fn === fn) : -1;\n"
    "    if (i >= 0) list.splice(i, 1);\n"
    "  }\n"
    "  dispatchEvent(event) {\n"
    "    const self = this ?? window;\n"
    "    event.target = event.srcElement = self;\n"
    "    for (let at = self; at; at = at === document ? window : at instanceof Node ? at.parentNode : null) {\n"
    "      event.currentTarget = at;\n"
    "      const own = at['on' + event.type];\n"
    "      if (typeof own === 'function') guard(own, at, event);\n"
    "      for (const l of [...(listeners.get(at)?.[event.type] ?? [])]) {\n"
    "        if (l.once) at.removeEventListener(event.type, l.fn);\n"
    "        if (typeof l.fn === 'function') guard(l.fn, at, event); else guard(l.fn.handleEvent, l.fn, event);\n"
    "        if (event.stopped === 2) return !event.defaultPrevented;\n"
    "      }\n"
    "      if (!event.bubbles || event.stopped) break;\n"
    "    }\n"
    "    return !event.defaultPrevented;\n"
    "  }\n"
    "}\n",

    "class Event {\n"
    "  constructor(type, init) {\n"
    "    this.type = String(type);\n"
    "    this.bubbles = this.cancelable = this.defaultPrevented = false;\n"
    "    this.detail = null;\n"
    "    Object.assign(this, init);\n"
    "    this.timeStamp = performance.now();\n"
    "    this.stopped = 0;\n"
    "  }\n"
    "  initEvent(type, bubbles, cancelable, detail) { Object.assign(this, { type, bubbles, cancelable, detail }); }\n"
    "  initCustomEvent(...args) { this.initEvent(...args); }\n"
    "  preventDefault() { if (this.cancelable) this.defaultPrevented = true; }\n"
    "  stopPropagation() { this.stopped ||= 1; }\n"
    "  stopImmediatePropagation() { this.stopped = 2; }\n"
    "  composedPath() { return this.target ? [this.target] : []; }\n"
    "}\n"
    "const eventClasses = {};\n"
    "for (const name of ['CustomEvent', 'UIEvent', 'MouseEvent', 'KeyboardEvent', 'PointerEvent', 'TouchEvent', 'FocusEvent',\n"
    "  'InputEvent', 'MessageEvent', 'ErrorEvent', 'ProgressEvent', 'PopStateEvent', 'HashChangeEvent', 'PromiseRejectionEvent'])\n"
    "  eventClasses[name] = { [name]: class extends Event {} }[name];\n"
    "const fire = (target, type, init) => target.dispatchEvent(new Event(type, init));\n"
    "class NodeList extends Array { item(i) { return this[i] ?? null; } namedItem(id) { return this.find(e => e.id === id || e.getAttribute('name') === id) ?? null; } }\n"
    "const list = array => Object.setPrototypeOf(array, NodeList.prototype);\n"
    "const siblings = (node, elementsOnly) => {\n"
    "  const out = [];\n"
    "  for (let n = N.link(node, FIRST); n; n = N.link(n, NEXT)) if (!elementsOnly || N.type(n) === 1) out.push(n);\n"
    "  return out;\n"
    "};\n"
    "const element = (node, way) => {\n"
    "  do node = N.link(node, way); while (node && N.type(node) !== 1);\n"
    "  return node;\n"
    "};\n"
    "const toNode = n => n instanceof Node ? n : N.text(String(n));\n"
    "const clear = node => { for (let c; (c = N.link(node, FIRST));) N.remove(c); };\n"
    "const cssEscape = s => String(s).replace(/[^\\w\\-\\u0080-\\uffff]/g, '\\\\$&').replace(/^(-?)(\\d)/, '$1\\\\3$2 ');\n"
    "function find(root, selector, mode) {\n"
    "  if (root === document) flushWrites();\n"
    "  return N.find(root, String(selector), mode);\n"
    "}\n",

    "const fresh = new Set();\n"
    "function insert(parent, node, ref) {\n"
    "  N.insert(parent, node, ref ?? null);\n"
    "  for (const s of fresh) {\n"
    "    const link = N.name(s) === 'link', external = N.attr(s, link ? 'href' : 'src') !== null;\n"
    "    if (!N.contains(document, s) || !external && (link || !N.textOf(s))) continue;\n"
    "    fresh.delete(s);\n"
    "    if (link) tasks.push(() => fire(s, 'load'));\n"
    "    else if (external || scriptType(s) === 'module') tasks.push(() => runScript(s)); else runScript(s);\n"
    "  }\n"
    "  return node;\n"
    "}\n"
    "class Node extends EventTarget {\n"
    "  get nodeType() { return N.type(this); }\n"
    "  get nodeName() {\n"
    "    const type = N.type(this);\n"
    "    return type === 1 ? this.tagName : type === 3 ? '#text' : type === 8 ? '#comment' : type === 9 ? '#document' : type === 11 ? '#document-fragment' : 'html';\n"
    "  }\n"
    "  get parentNode() { return N.link(this, UP); }\n"
    "  get parentElement() { const p = N.link(this, UP); return p && N.type(p) === 1 ? p : null; }\n"
    "  get firstChild() { return N.link(this, FIRST); }\n"
    "  get lastChild() { return N.link(this, LAST); }\n"
    "  get nextSibling() { return N.link(this, NEXT); }\n"
    "  get previousSibling() { return N.link(this, PREV); }\n"
    "  get nextElementSibling() { return element(this, NEXT); }\n"
    "  get previousElementSibling() { return element(this, PREV); }\n"
    "  get firstElementChild() { return siblings(this, true)[0] ?? null; }\n"
    "  get lastElementChild() { return siblings(this, true).at(-1) ?? null; }\n"
    "  get childNodes() { return list(siblings(this, false)); }\n"
    "  get children() { return list(siblings(this, true)); }\n"
    "  get childElementCount() { return siblings(this, true).length; }\n"
    "  get ownerDocument() { return this === document ? null : document; }\n"
    "  get isConnected() { return N.contains(document, this); }\n"
    "  get baseURI() { return baseURL(); }\n"
    "  get nodeValue() { return N.data(this); }\n"
    "  set nodeValue(v) { if (N.data(this) !== null) N.setData(this, String(v ?? '')); }\n"
    "  get textContent() { return this === document ? null : N.data(this) ?? N.textOf(this); }\n"
    "  set textContent(v) {\n"
    "    if (N.data(this) !== null) return N.setData(this, String(v ?? ''));\n"
    "    clear(this);\n"
    "    if (v !== null && v !== '') N.insert(this, N.text(String(v)), null);\n"
    "  }\n"
    "  hasChildNodes() { return N.link(this, FIRST) !== null; }\n"
    "  contains(other) { return !!other && N.contains(this, other); }\n"
    "  getRootNode() { let n = this; for (let p; (p = N.link(n, UP));) n = p; return n; }\n"
    "  isSameNode(other) { return this === other; }\n"
    "  isEqualNode(other) { return !!other && N.html(this, true) === N.html(other, true); }\n"
    "  compareDocumentPosition(other) {\n"
    "    if (this === other) return 0;\n"
    "    if (N.contains(this, other)) return 20;\n"
    "    if (N.contains(other, this)) return 10;\n"
    "    const path = n => { const out = []; for (; n; n = N.link(n, UP)) out.unshift(n); return out; };\n"
    "    const a = path(this), b = path(other);\n"
    "    if (a[0] !== b[0]) return 35;\n"
    "    let i = 0; while (a[i] === b[i]) i++;\n"
    "    for (let n = a[i]; n; n = N.link(n, NEXT)) if (n === b[i]) return 4;\n"
    "    return 2;\n"
    "  }\n"
    "  normalize() {}\n"
    "  cloneNode(deep) { const copy = N.clone(this, !!deep); if (fresh.has(this)) fresh.add(copy); return copy; }\n"
    "  appendChild(node) { return insert(this, node, null); }\n"
    "  insertBefore(node, ref) { return insert(this, node, ref); }\n"
    "  removeChild(node) {\n"
    "    if (N.link(node, UP) !== this) throw new DOMException('The node is not a child of this node', 'NotFoundError');\n"
    "    N.remove(node); return node;\n"
    "  }\n"
    "  replaceChild(node, old) { insert(this, node, old); if (node !== old) N.remove(old); return old; }\n"
    "  remove() { N.remove(this); }\n"
    "  before(...nodes) { const p = N.link(this, UP); if (p) for (const n of nodes) insert(p, toNode(n), this); }\n"
    "  after(...nodes) { const p = N.link(this, UP), ref = N.link(this, NEXT); if (p) for (const n of nodes) insert(p, toNode(n), ref); }\n"
    "  replaceWith(...nodes) { if (nodes.includes(this)) return; this.before(...nodes); N.remove(this); }\n"
    "  append(...nodes) { for (const n of nodes) insert(this, toNode(n), null); }\n"
    "  prepend(...nodes) { const ref = N.link(this, FIRST); for (const n of nodes) insert(this, toNode(n), ref); }\n"
    "  replaceChildren(...nodes) { clear(this); this.append(...nodes); }\n"
    "  querySelector(s) { return find(this, s, 1); }\n"
    "  querySelectorAll(s) { return list(find(this, s, 0)); }\n"
    "  getElementsByTagName(name) { return list(find(this, name === '*' ? '*' : cssEscape(name), 0)); }\n"
    "  getElementsByTagNameNS(_, name) { return this.getElementsByTagName(name); }\n"
    "  getElementsByClassName(names) {\n"
    "    const s = String(names).trim();\n"
    "    return list(s ? find(this, s.split(/\\s+/).map(c => '.' + cssEscape(c)).join(''), 0) : []);\n"
    "  }\n"
    "}\n"
    "['ELEMENT_NODE', 'ATTRIBUTE_NODE', 'TEXT_NODE', 'CDATA_SECTION_NODE', , , 'PROCESSING_INSTRUCTION_NODE', 'COMMENT_NODE', 'DOCUMENT_NODE',\n"
    "  'DOCUMENT_TYPE_NODE', 'DOCUMENT_FRAGMENT_NODE'].forEach((name, i) => { Node[name] = Node.prototype[name] = i + 1; });\n",

    "class CharacterData extends Node {\n"
    "  get data() { return N.data(this); }\n"
    "  set data(v) { N.setData(this, String(v ?? '')); }\n"
    "  get length() { return N.data(this).length; }\n"
    "  appendData(s) { this.data += s; }\n"
    "}\n"
    "class Text extends CharacterData { get wholeText() { return N.data(this); } }\n"
    "class Comment extends CharacterData {}\n"
    "class DocumentFragment extends Node { getElementById(id) { return find(this, '#' + cssEscape(id), 1); } }\n"
    "class DOMTokenList {\n"
    "  #el; #name;\n"
    "  constructor(el, name) { this.#el = el; this.#name = name; }\n"
    "  get value() { return N.attr(this.#el, this.#name) ?? ''; }\n"
    "  set value(v) { N.setAttr(this.#el, this.#name, String(v)); }\n"
    "  #tokens() { return new Set(this.value.split(/\\s+/).filter(Boolean)); }\n"
    "  get length() { return this.#tokens().size; }\n"
    "  item(i) { return [...this.#tokens()][i] ?? null; }\n"
    "  contains(c) { return this.#tokens().has(String(c)); }\n"
    "  add(...names) { const t = this.#tokens(); for (const c of names) t.add(String(c)); this.value = [...t].join(' '); }\n"
    "  remove(...names) { const t = this.#tokens(); for (const c of names) t.delete(String(c)); if (N.attr(this.#el, this.#name) !== null) this.value = [...t].join(' '); }\n"
    "  toggle(c, force) { const on = force ?? !this.contains(c); if (on) this.add(c); else this.remove(c); return !!on; }\n"
    "  replace(a, b) { if (!this.contains(a)) return false; this.remove(a); this.add(b); return true; }\n"
    "  supports() { return true; }\n"
    "  forEach(fn, self) { [...this.#tokens()].forEach(fn, self); }\n"
    "  [Symbol.iterator]() { return this.#tokens().values(); }\n"
    "  toString() { return this.value; }\n"
    "}\n"
    "function styleOf(el) {\n"
    "  const read = () => new Map([...(N.attr(el, 'style') ?? '').matchAll(/([\\w-]+)\\s*:\\s*((?:[^;(]|\\([^)]*\\))*)/g)].map(m => [m[1].toLowerCase(), m[2].trim()]));\n"
    "  const write = (name, value) => {\n"
    "    const map = read();\n"
    "    if (value === '' || value == null) { if (!map.delete(name)) return; } else map.set(name, String(value));\n"
    "    N.setAttr(el, 'style', [...map].map(([k, v]) => k + ': ' + v).join('; '));\n"
    "  };\n"
    "  const name = k => k === 'cssFloat' ? 'float' : k.startsWith('--') ? k : kebab(k);\n"
    "  const methods = {\n"
    "    getPropertyValue: k => read().get(name(k)) ?? '', getPropertyPriority: () => '',\n"
    "    setProperty: (k, v) => write(name(k), v),\n"
    "    removeProperty: k => { const old = read().get(name(k)) ?? ''; write(name(k), ''); return old; },\n"
    "    item: i => [...read().keys()][i] ?? '',\n"
    "  };\n"
    "  return new Proxy({}, {\n"
    "    get: (_, k) => typeof k === 'symbol' ? undefined : k === 'cssText' ? N.attr(el, 'style') ?? '' : k === 'length' ? read().size : methods[k] ?? read().get(name(k)) ?? '',\n"
    "    set: (_, k, v) => { if (k === 'cssText') N.setAttr(el, 'style', String(v)); else write(name(String(k)), v); return true; },\n"
    "    has: (_, k) => typeof k === 'string',\n"
    "  });\n"
    "}\n"
    "const datasetOf = el => new Proxy({}, {\n"
    "  get: (_, k) => typeof k === 'symbol' ? undefined : N.attr(el, 'data-' + kebab(k)) ?? undefined,\n"
    "  set: (_, k, v) => { N.setAttr(el, 'data-' + kebab(k), String(v)); return true; },\n"
    "  has: (_, k) => typeof k === 'string' && N.attr(el, 'data-' + kebab(k)) !== null,\n"
    "  deleteProperty: (_, k) => { N.delAttr(el, 'data-' + kebab(k)); return true; },\n"
    "  ownKeys: () => el.getAttributeNames().filter(n => n.startsWith('data-')).map(n => camel(n.slice(5))),\n"
    "  getOwnPropertyDescriptor: (_, k) => ({ value: N.attr(el, 'data-' + kebab(String(k))) ?? undefined, writable: true, enumerable: true, configurable: true }),\n"
    "});\n"
    "const cached = make => { const cache = new WeakMap(); return el => cache.get(el) ?? (cache.set(el, make(el)), cache.get(el)); };\n"
    "const styleFor = cached(styleOf), datasetFor = cached(datasetOf), classListFor = cached(el => new DOMTokenList(el, 'class')), relListFor = cached(el => new DOMTokenList(el, 'rel'));\n"
    "const parseInto = (context, html) => N.parse(context, String(html ?? ''));\n",

    "class Element extends Node {\n"
    "  get localName() { return N.name(this); }\n"
    "  get tagName() { return this.namespaceURI === XHTML ? N.name(this).toUpperCase() : N.name(this); }\n"
    "  get namespaceURI() { return N.ns(this); }\n"
    "  get prefix() { return null; }\n"
    "  get classList() { return classListFor(this); }\n"
    "  set classList(v) { N.setAttr(this, 'class', String(v)); }\n"
    "  get dataset() { return datasetFor(this); }\n"
    "  get style() { return styleFor(this); }\n"
    "  set style(v) { N.setAttr(this, 'style', String(v)); }\n"
    "  get attributes() {\n"
    "    const flat = N.attrs(this), out = [];\n"
    "    for (let i = 0; i < flat.length; i += 2) {\n"
    "      out.push({ name: flat[i], nodeName: flat[i], localName: flat[i], value: flat[i + 1], nodeValue: flat[i + 1], specified: true, ownerElement: this });\n"
    "      out[flat[i]] = out[i / 2];\n"
    "    }\n"
    "    return Object.assign(out, { item: i => out[i] ?? null, getNamedItem: n => out.find(a => a.name === n) ?? null });\n"
    "  }\n"
    "  getAttributeNames() { return N.attrs(this).filter((_, i) => i % 2 === 0); }\n"
    "  getAttribute(name) { return N.attr(this, String(name)); }\n"
    "  getAttributeNode(name) { return this.attributes.getNamedItem(String(name).toLowerCase()); }\n"
    "  getAttributeNS(_, name) { return N.attr(this, String(name)); }\n"
    "  setAttribute(name, value) { N.setAttr(this, String(name), String(value)); }\n"
    "  setAttributeNS(_, name, value) { N.setAttr(this, String(name), String(value)); }\n"
    "  removeAttribute(name) { N.delAttr(this, String(name)); }\n"
    "  removeAttributeNS(_, name) { N.delAttr(this, String(name)); }\n"
    "  hasAttribute(name) { return N.attr(this, String(name)) !== null; }\n"
    "  hasAttributes() { return N.attrs(this).length > 0; }\n"
    "  toggleAttribute(name, force) {\n"
    "    const on = force ?? !this.hasAttribute(name);\n"
    "    if (on) { if (!this.hasAttribute(name)) this.setAttribute(name, ''); } else this.removeAttribute(name);\n"
    "    return !!on;\n"
    "  }\n"
    "  get content() { return N.name(this) === 'template' ? N.content(this) : N.name(this) === 'meta' ? N.attr(this, 'content') ?? '' : undefined; }\n"
    "  set content(v) { N.setAttr(this, 'content', String(v)); }\n"
    "  get innerHTML() { return N.html(N.content(this) ?? this, false); }\n"
    "  set innerHTML(html) { const target = N.content(this) ?? this, parsed = parseInto(this, html); clear(target); N.insert(target, parsed, null); }\n"
    "  get outerHTML() { return N.html(this, true); }\n"
    "  set outerHTML(html) { this.replaceWith(parseInto(N.link(this, UP) ?? this, html)); }\n"
    "  get innerText() { return N.textOf(this); }\n"
    "  set innerText(v) { this.textContent = v; }\n"
    "  get outerText() { return N.textOf(this); }\n"
    "  insertAdjacentHTML(where, html) {\n"
    "    where = String(where).toLowerCase();\n"
    "    const outside = where === 'beforebegin' || where === 'afterend';\n"
    "    this.insertAdjacentElement(where, parseInto(outside ? N.link(this, UP) : this, html));\n"
    "  }\n"
    "  insertAdjacentElement(where, node) {\n"
    "    switch (String(where).toLowerCase()) {\n"
    "      case 'beforebegin': this.before(node); break;\n"
    "      case 'afterbegin': this.prepend(node); break;\n"
    "      case 'beforeend': this.append(node); break;\n"
    "      case 'afterend': this.after(node); break;\n"
    "      default: throw new DOMException('Unknown position', 'SyntaxError');\n"
    "    }\n"
    "    return node;\n"
    "  }\n"
    "  insertAdjacentText(where, s) { this.insertAdjacentElement(where, N.text(String(s))); }\n"
    "  matches(s) { return find(this, s, 2); }\n"
    "  webkitMatchesSelector(s) { return find(this, s, 2); }\n"
    "  closest(s) { for (let e = this; e; e = e.parentElement) if (find(e, s, 2)) return e; return null; }\n"
    "  getBoundingClientRect() { return { x: 0, y: 0, top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 }; }\n"
    "  getClientRects() { return []; }\n"
    "  click() { fire(this, 'click', { bubbles: true, cancelable: true }); }\n"
    "  toString() { return N.name(this) === 'a' ? this.href : '[object HTMLElement]'; }\n"
    "}\n"
    "define(Element.prototype, { focus: noop, blur: noop, scrollIntoView: noop, scrollTo: noop, scrollBy: noop, animate: () => ({ finished: Promise.resolve(), cancel: noop, play: noop, pause: noop }) });\n"
    "class HTMLElement extends Element {}\n",

    "const XHTML = 'http://www.w3.org/1999/xhtml';\n"
    "const reflect = { id: 'id', className: 'class', htmlFor: 'for' };\n"
    "for (const k of ['name', 'type', 'title', 'alt', 'rel', 'target', 'placeholder', 'lang', 'dir', 'media', 'method', 'srcset', 'role', 'integrity', 'width', 'height', 'label', 'nonce', 'charset']) reflect[k] = k;\n"
    "for (const k in reflect) accessor(Element.prototype, k, function () { return N.attr(this, reflect[k]) ?? ''; }, function (v) { N.setAttr(this, reflect[k], String(v)); });\n"
    "for (const k of ['checked', 'disabled', 'selected', 'hidden', 'async', 'defer', 'multiple', 'readOnly', 'required', 'noModule', 'open'])\n"
    "  accessor(Element.prototype, k, function () { return N.attr(this, k) !== null; }, function (v) { this.toggleAttribute(k, !!v); });\n"
    "for (const k of ['href', 'src', 'action'])\n"
    "  accessor(Element.prototype, k, function () { const v = N.attr(this, k); return v === null ? '' : resolve(v) ?? v; }, function (v) { N.setAttr(this, k, String(v)); });\n"
    "for (const k of ['protocol', 'host', 'hostname', 'port', 'pathname', 'search', 'hash', 'origin'])\n"
    "  accessor(Element.prototype, k, function () { if (N.name(this) === 'a') return URL.canParse(this.href) ? new URL(this.href)[k] : ''; });\n"
    "for (const k of ['offsetWidth', 'offsetHeight', 'offsetTop', 'offsetLeft', 'clientWidth', 'clientHeight', 'clientTop', 'clientLeft', 'scrollWidth', 'scrollHeight'])\n"
    "  accessor(Element.prototype, k, () => 0);\n"
    "for (const k of ['scrollTop', 'scrollLeft']) accessor(Element.prototype, k, () => 0, noop);\n"
    "accessor(Element.prototype, 'offsetParent', function () { return this.parentElement; });\n"
    "accessor(Element.prototype, 'text', function () { return N.textOf(this); }, function (v) { this.textContent = v; });\n"
    "accessor(Element.prototype, 'options', function () { return N.name(this) === 'select' ? this.querySelectorAll('option') : undefined; });\n"
    "accessor(Element.prototype, 'tabIndex', () => -1, noop);\n"
    "accessor(Element.prototype, 'relList', function () { return ['link', 'a', 'area', 'form'].includes(N.name(this)) ? relListFor(this) : undefined; });\n"
    "const values = new WeakMap(), valued = new Set(['input', 'textarea', 'select', 'option', 'button', 'li', 'param', 'progress']);\n"
    "accessor(Element.prototype, 'defaultValue', function () { return N.name(this) === 'textarea' ? N.textOf(this) : N.attr(this, 'value') ?? ''; });\n"
    "accessor(Element.prototype, 'value', function () {\n"
    "  const name = N.name(this);\n"
    "  if (!valued.has(name)) return undefined;\n"
    "  if (values.has(this)) return values.get(this);\n"
    "  if (name === 'select') return (this.querySelector('option[selected]') ?? this.querySelector('option'))?.value ?? '';\n"
    "  return N.attr(this, 'value') ?? (name === 'textarea' || name === 'option' ? N.textOf(this) : '');\n"
    "}, function (v) { values.set(this, String(v ?? '')); });\n"
    "const tagClasses = {};\n"
    "for (const [name, tags] of Object.entries({ Anchor: 'a', Body: 'body', Button: 'button', Canvas: 'canvas', Div: 'div', Form: 'form', Head: 'head', Html: 'html', IFrame: 'iframe',\n"
    "  Image: 'img', Input: 'input', Link: 'link', Media: 'video audio', Meta: 'meta', Option: 'option', Script: 'script', Select: 'select', Span: 'span', Style: 'style', Template: 'template',\n"
    "  TextArea: 'textarea', Video: 'video' })) {\n"
    "  const names = tags.split(' '), id = 'HTML' + name + 'Element';\n"
    "  tagClasses[id] = { [id]: class extends HTMLElement { static [Symbol.hasInstance](o) { return o instanceof Element && names.includes(N.name(o)); } } }[id];\n"
    "}\n"
    "class SVGElement extends Element { static [Symbol.hasInstance](o) { return o instanceof Element && o.namespaceURI.endsWith('/svg'); } }\n",

    "let ready = 'loading', currentScript = null, writes = '', writeAfter = null;\n"
    "const cookies = new Map();\n"
    "const child = (root, name) => siblings(root, true).find(e => N.name(e) === name) ?? null;\n"
    "function flushWrites() {\n"
    "  if (!writes) return;\n"
    "  const html = writes; writes = '';\n"
    "  const anchor = writeAfter ?? currentScript;\n"
    "  const connected = anchor && N.contains(document, anchor);\n"
    "  const parent = connected ? N.link(anchor, UP) : document.body ?? document.documentElement;\n"
    "  const parsed = parseInto(parent, html), last = N.link(parsed, LAST), scripts = N.find(parsed, 'script', 0);\n"
    "  N.insert(parent, parsed, connected ? N.link(anchor, NEXT) : null);\n"
    "  writeAfter = last ?? writeAfter;\n"
    "  boot.unshift(...scripts.map(s => () => runScript(s)));\n"
    "}\n"
    "class Document extends Node {\n"
    "  get documentElement() { return siblings(this, true)[0] ?? null; }\n"
    "  get head() { return child(this.documentElement, 'head'); }\n"
    "  get body() { return child(this.documentElement, 'body'); }\n"
    "  get title() { return this.querySelector('title')?.textContent.trim() ?? ''; }\n"
    "  set title(v) { let t = this.querySelector('title'); if (!t) this.head?.appendChild(t = this.createElement('title')); if (t) t.textContent = v; }\n"
    "  createElement(name) { const el = N.create(String(name), ''); if (N.name(el) === 'script' || N.name(el) === 'link') fresh.add(el); return el; }\n"
    "  createElementNS(ns, name) { return !ns || ns === XHTML ? this.createElement(name) : N.create(String(name), String(ns)); }\n"
    "  createTextNode(s) { return N.text(String(s)); }\n"
    "  createComment(s) { return N.comment(String(s)); }\n"
    "  createDocumentFragment() { return N.fragment(); }\n"
    "  createEvent() { return new Event(''); }\n"
    "  createRange() {\n"
    "    return { createContextualFragment: html => parseInto(document.body, html), setStart: noop, setEnd: noop, setStartBefore: noop, setEndAfter: noop, selectNode: noop,\n"
    "      selectNodeContents: noop, collapse: noop, getBoundingClientRect: Element.prototype.getBoundingClientRect, getClientRects: () => [], commonAncestorContainer: document };\n"
    "  }\n"
    "  createTreeWalker(root, show = 0xffffffff, filter = null) {\n"
    "    const accept = typeof filter === 'function' ? filter : filter?.acceptNode?.bind(filter);\n"
    "    return { root, currentNode: root, nextNode() {\n"
    "      for (let n = this.currentNode; ;) {\n"
    "        let next = N.link(n, FIRST);\n"
    "        while (!next) { if (n === root) return null; next = N.link(n, NEXT); if (!next) { n = N.link(n, UP); if (!n) return null; } }\n"
    "        n = next; if (show >>> (N.type(n) - 1) & 1 && (!accept || accept(n) === 1)) return this.currentNode = n;\n"
    "      }\n"
    "    } };\n"
    "  }\n"
    "  importNode(node, deep) { return node.cloneNode(deep); }\n"
    "  adoptNode(node) { N.remove(node); return node; }\n"
    "  getElementById(id) { flushWrites(); return N.byId(String(id)); }\n"
    "  getElementsByName(name) { return this.querySelectorAll('[name=' + JSON.stringify(String(name)) + ']'); }\n"
    "  write(...parts) { writes += parts.join(''); if (!currentScript) flushWrites(); }\n"
    "  writeln(...parts) { this.write(...parts, '\\n'); }\n"
    "  get cookie() { return [...cookies].map(([k, v]) => k + '=' + v).join('; '); }\n"
    "  set cookie(v) {\n"
    "    const [pair, ...rest] = String(v).split(';'), at = pair.indexOf('=');\n"
    "    const name = pair.slice(0, Math.max(at, 0)).trim();\n"
    "    const expires = rest.map(r => /^\\s*expires\\s*=(.*)/i.exec(r)?.[1]).find(Boolean);\n"
    "    if (rest.some(r => /^\\s*max-age\\s*=\\s*(0|-)/i.test(r)) || Date.parse(expires) <= Date.now()) cookies.delete(name); else cookies.set(name, pair.slice(at + 1).trim());\n"
    "    N.cookie(name, String(v));\n"
    "  }\n"
    "  get readyState() { return ready; }\n"
    "  get currentScript() { return currentScript; }\n"
    "  get defaultView() { return window; }\n"
    "  get location() { return location; }\n"
    "  set location(v) { navigate(v); }\n"
    "  get URL() { return page.href; }\n"
    "  get documentURI() { return page.href; }\n"
    "  get domain() { return page.hostname; }\n"
    "  get activeElement() { return this.body; }\n"
    "  get scrollingElement() { return this.documentElement; }\n"
    "  get doctype() { return siblings(this, false).find(n => N.type(n) === 10) ?? null; }\n"
    "  get forms() { return this.querySelectorAll('form'); }\n"
    "  get images() { return this.querySelectorAll('img'); }\n"
    "  get links() { return this.querySelectorAll('a[href]'); }\n"
    "  get scripts() { return this.querySelectorAll('script'); }\n"
    "}\n"
    "define(Document.prototype, { open: noop, close: noop, hasFocus: () => true, execCommand: () => false, elementFromPoint: () => null, getSelection: () => null,\n"
    "  referrer: '', compatMode: 'CSS1Compat', characterSet: 'UTF-8', charset: 'UTF-8', contentType: 'text/html', hidden: false, visibilityState: 'visible', styleSheets: [],\n"
    "  fonts: { ready: Promise.resolve(), load: () => Promise.resolve([]), addEventListener: noop },\n"
    "  implementation: { hasFeature: () => true, createHTMLDocument: title => new DetachedDocument('<title>' + (title ?? '') + '</title>') } });\n"
    "class HTMLDocument extends Document {}\n"
    "class DetachedDocument {\n"
    "  constructor(html) { this.documentElement = N.create('html', ''); N.insert(this.documentElement, parseInto(this.documentElement, html), null); }\n"
    "  get head() { return child(this.documentElement, 'head'); }\n"
    "  get body() { return child(this.documentElement, 'body'); }\n"
    "  get title() { return this.querySelector('title')?.textContent ?? ''; }\n"
    "  querySelector(s) { return find(this.documentElement, s, 1); }\n"
    "  querySelectorAll(s) { return list(find(this.documentElement, s, 0)); }\n"
    "  getElementsByTagName(s) { return this.documentElement.getElementsByTagName(s); }\n"
    "  getElementById(id) { return this.querySelector('#' + cssEscape(id)); }\n"
    "}\n"
    "for (const k of ['createElement', 'createElementNS', 'createTextNode', 'createComment', 'createDocumentFragment'])\n"
    "  define(DetachedDocument.prototype, { [k]: (...args) => document[k](...args) });\n"
    "class DOMParser { parseFromString(html) { return new DetachedDocument(html); } }\n"
    "class XMLSerializer { serializeToString(node) { return N.html(node, true); } }\n"
    "N.protos([HTMLElement.prototype, Text.prototype, Comment.prototype, DocumentFragment.prototype, Node.prototype]);\n"
    "Object.setPrototypeOf(document, HTMLDocument.prototype);\n",

    "const ports = { 'http:': '80', 'https:': '443', 'ws:': '80', 'wss:': '443', 'ftp:': '21', 'file:': '' };\n"
    "const encode = s => s.replace(/[\\s\"<>`{}]|[^\\x00-\\x7f]+/g, c => encodeURIComponent(c));\n"
    "class URL {\n"
    "  #params = null;\n"
    "  constructor(input, base) {\n"
    "    let rest = String(input).trim();\n"
    "    const scheme = /^([a-zA-Z][\\w+.\\-]*):/.exec(rest);\n"
    "    let from = null;\n"
    "    if (scheme) { this.protocol = scheme[0].toLowerCase(); rest = rest.slice(scheme[0].length); }\n"
    "    else { if (base === undefined) throw new TypeError('Invalid URL'); from = base instanceof URL ? base : new URL(base); this.protocol = from.protocol; }\n"
    "    const cut = c => { const i = rest.indexOf(c), tail = i < 0 ? '' : rest.slice(i); if (i >= 0) rest = rest.slice(0, i); return tail.length > 1 ? encode(tail) : ''; };\n"
    "    const hasQuery = rest.split('#')[0].includes('?');\n"
    "    this.hash = cut('#'); this._search = cut('?');\n"
    "    this.username = this.password = this.hostname = this.port = '';\n"
    "    if (scheme && !(this.protocol in ports)) { this.opaque = true; this.pathname = rest; return; }\n"
    "    rest = rest.replace(/\\\\/g, '/');\n"
    "    if (scheme || rest.startsWith('//')) {\n"
    "      rest = rest.replace(/^\\/*/, '');\n"
    "      const slash = rest.indexOf('/');\n"
    "      const m = /^(?:([^:@]*)(?::([^@]*))?@)?(\\[[^\\]]*\\]|[^:\\[\\]\\s]*)(?::(\\d*))?$/.exec(slash < 0 ? rest : rest.slice(0, slash));\n"
    "      if (!m || !m[3] && this.protocol !== 'file:') throw new TypeError('Invalid URL');\n"
    "      this.username = m[1] ?? ''; this.password = m[2] ?? ''; this.hostname = m[3].toLowerCase();\n"
    "      this.port = m[4] && m[4] !== ports[this.protocol] ? m[4] : '';\n"
    "      rest = slash < 0 ? '/' : rest.slice(slash);\n"
    "    } else {\n"
    "      if (from.opaque) throw new TypeError('Invalid URL');\n"
    "      this.username = from.username; this.password = from.password; this.hostname = from.hostname; this.port = from.port;\n"
    "      if (!rest) { rest = from.pathname; if (!hasQuery) this._search = from.search; }\n"
    "      else if (rest[0] !== '/') rest = from.pathname.slice(0, from.pathname.lastIndexOf('/') + 1) + rest;\n"
    "    }\n"
    "    const out = [], parts = rest.split('/').slice(1);\n"
    "    parts.forEach((p, i) => {\n"
    "      const dots = p.replace(/%2e/gi, '.');\n"
    "      if (dots === '..') out.pop(); else if (dots !== '.') return void out.push(p);\n"
    "      if (i === parts.length - 1) out.push('');\n"
    "    });\n"
    "    this.pathname = encode('/' + out.join('/'));\n"
    "  }\n"
    "  get search() { return this._search; }\n"
    "  set search(v) { v = String(v).replace(/^\\?/, ''); this._search = v && '?' + encode(v); this.#params = null; }\n"
    "  get searchParams() { return this.#params ?""?= new URLSearchParams(this._search, s => { this._search = s && '?' + s; }); }\n"
    "  get host() { return this.hostname + (this.port && ':' + this.port); }\n"
    "  set host(v) { [this.hostname, this.port = ''] = String(v).split(':'); }\n"
    "  get origin() { return this.opaque || this.protocol === 'file:' ? 'null' : this.protocol + '//' + this.host; }\n"
    "  get href() {\n"
    "    const user = this.username && this.username + (this.password && ':' + this.password) + '@';\n"
    "    return this.protocol + (this.opaque ? '' : '//' + user + this.host) + this.pathname + this.search + this.hash;\n"
    "  }\n"
    "  toString() { return this.href; }\n"
    "  toJSON() { return this.href; }\n"
    "  static canParse(u, base) { try { new URL(u, base); return true; } catch { return false; } }\n"
    "  static createObjectURL(blob) {\n"
    "    if (!(blob instanceof Blob)) throw new TypeError('parameter 1 is not of type \\'Blob\\'');\n"
    "    const url = 'blob:' + page.origin + '/' + ++lastObjectURL;\n"
    "    objectURLs.set(url, blob); return url;\n"
    "  }\n"
    "  static revokeObjectURL(url) { objectURLs.delete(String(url)); }\n"
    "}\n"
    "const formEncode = s => encodeURIComponent(s).replace(/%20/g, '+').replace(/[!'()~]/g, c => '%' + c.charCodeAt(0).toString(16).toUpperCase());\n"
    "const formDecode = s => { s = s.replace(/\\+/g, ' '); try { return decodeURIComponent(s); } catch { return s; } };\n"
    "class URLSearchParams {\n"
    "  #pairs = []; #changed;\n"
    "  constructor(init = '', changed = noop) {\n"
    "    this.#changed = changed;\n"
    "    if (typeof init === 'object' && init) for (const [k, v] of init[Symbol.iterator] ? init : Object.entries(init)) this.#pairs.push([String(k), String(v)]);\n"
    "    else for (const part of String(init).replace(/^\\?/, '').split('&')) if (part) {\n"
    "      const at = part.indexOf('=');\n"
    "      this.#pairs.push(at < 0 ? [formDecode(part), ''] : [formDecode(part.slice(0, at)), formDecode(part.slice(at + 1))]);\n"
    "    }\n"
    "  }\n"
    "  get size() { return this.#pairs.length; }\n"
    "  append(k, v) { this.#pairs.push([String(k), String(v)]); this.#changed(this.toString()); }\n"
    "  delete(k) { this.#pairs = this.#pairs.filter(p => p[0] !== String(k)); this.#changed(this.toString()); }\n"
    "  get(k) { return this.#pairs.find(p => p[0] === String(k))?.[1] ?? null; }\n"
    "  getAll(k) { return this.#pairs.filter(p => p[0] === String(k)).map(p => p[1]); }\n"
    "  has(k) { return this.#pairs.some(p => p[0] === String(k)); }\n"
    "  set(k, v) {\n"
    "    const first = this.#pairs.find(p => p[0] === String(k));\n"
    "    if (!first) return this.append(k, v);\n"
    "    first[1] = String(v);\n"
    "    this.#pairs = this.#pairs.filter(p => p === first || p[0] !== first[0]);\n"
    "    this.#changed(this.toString());\n"
    "  }\n"
    "  sort() { this.#pairs.sort((a, b) => a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0); this.#changed(this.toString()); }\n"
    "  forEach(fn, self) { for (const [k, v] of this.#pairs) fn.call(self, v, k, this); }\n"
    "  entries() { return this.#pairs.map(p => [...p]).values(); }\n"
    "  keys() { return this.#pairs.map(p => p[0]).values(); }\n"
    "  values() { return this.#pairs.map(p => p[1]).values(); }\n"
    "  [Symbol.iterator]() { return this.entries(); }\n"
    "  toString() { return this.#pairs.map(([k, v]) => formEncode(k) + '=' + formEncode(v)).join('&'); }\n"
    "}\n"
    "class FormData extends URLSearchParams { constructor() { super(); } }\n",

    "let page = new URL(N.url), left = false;\n"
    "function baseURL() {\n"
    "  const base = N.find(document, 'base[href]', 1);\n"
    "  return base && URL.canParse(N.attr(base, 'href'), page) ? new URL(N.attr(base, 'href'), page).href : page.href;\n"
    "}\n"
    "const resolve = u => { try { return new URL(u, baseURL()).href; } catch { return null; } };\n"
    "function navigate(to) {\n"
    "  const target = resolve(String(to));\n"
    "  if (!target || !/^https?:/.test(target)) return;\n"
    "  if (target.split('#')[0] === page.href.split('#')[0] && target.includes('#')) page = new URL(target);\n"
    "  else { left = true; N.navigate(target); }\n"
    "}\n"
    "function reload() { if (cookies.size && now < 5000) { left = true; N.navigate(page.href); } }\n"
    "const location = { assign: navigate, replace: navigate, reload, toString: () => page.href, ancestorOrigins: [] };\n"
    "for (const k of ['href', 'protocol', 'host', 'hostname', 'port', 'pathname', 'search', 'hash'])\n"
    "  accessor(location, k, () => page[k], v => { const u = new URL(page); if (k === 'href') return navigate(v); u[k] = k === 'hash' ? '#' + String(v).replace(/^#/, '') : v; navigate(u.href); });\n"
    "accessor(location, 'origin', () => page.origin);\n"
    "const history = { state: null, length: 1, scrollRestoration: 'auto', back: noop, forward: noop, go: noop,\n"
    "  pushState(state, _, u) { this.state = state; if (u != null) page = new URL(u, page); }, replaceState(state, _, u) { this.pushState(state, _, u); } };\n"
    "class Headers {\n"
    "  #map = new Map();\n"
    "  constructor(init) { if (init) for (const [k, v] of init[Symbol.iterator] ? init : Object.entries(init)) this.append(k, v); }\n"
    "  append(k, v) { k = String(k).toLowerCase(); this.#map.set(k, this.#map.has(k) ? this.#map.get(k) + ', ' + v : String(v)); }\n"
    "  set(k, v) { this.#map.set(String(k).toLowerCase(), String(v)); }\n"
    "  get(k) { return this.#map.get(String(k).toLowerCase()) ?? null; }\n"
    "  has(k) { return this.#map.has(String(k).toLowerCase()); }\n"
    "  delete(k) { this.#map.delete(String(k).toLowerCase()); }\n"
    "  forEach(fn, self) { this.#map.forEach((v, k) => fn.call(self, v, k, this)); }\n"
    "  entries() { return this.#map.entries(); }\n"
    "  keys() { return this.#map.keys(); }\n"
    "  values() { return this.#map.values(); }\n"
    "  [Symbol.iterator]() { return this.#map.entries(); }\n"
    "}\n"
    "class Response {\n"
    "  #body; #stream = null;\n"
    "  constructor(body = null, init = {}) {\n"
    "    this.#body = isBinary(body) || body instanceof ReadableStream ? body : body == null ? null : String(body);\n"
    "    this.status = init.status ?? 200; this.ok = this.status >= 200 && this.status < 300;\n"
    "    this.statusText = init.statusText ?? ''; this.headers = new Headers(init.headers);\n"
    "    this.url = init.url ?? ''; this.type = 'basic'; this.redirected = false; this.bodyUsed = false;\n"
    "  }\n"
    "  get body() { return this.#stream ?""?= this.#body instanceof ReadableStream ? this.#body : this.#body === null ? null : streamOf(this.#body); }\n"
    "  async #read() {\n"
    "    if (!this.#stream && !(this.#body instanceof ReadableStream)) return this.#body;\n"
    "    const parts = []; for await (const part of this.body) parts.push(bytesOf(part));\n"
    "    return joinBytes(parts);\n"
    "  }\n"
    "  async text() { return textOf(await this.#read()); }\n"
    "  async json() { return JSON.parse(textOf(await this.#read())); }\n"
    "  async bytes() { return bytesOf(await this.#read()).slice(); }\n"
    "  async arrayBuffer() { return (await this.bytes()).buffer; }\n"
    "  async blob() { return new Blob([await this.bytes()], { type: this.headers.get('content-type') ?? '' }); }\n"
    "  clone() {\n"
    "    if (!this.#stream && !(this.#body instanceof ReadableStream)) return new Response(this.#body, this);\n"
    "    const [mine, other] = this.body.tee(); this.#stream = mine; return new Response(other, this);\n"
    "  }\n"
    "  static json(data, init) { return new Response(JSON.stringify(data), { ...init, headers: { 'content-type': 'application/json' } }); }\n"
    "}\n"
    "class Request {\n"
    "  constructor(input, init = {}) {\n"
    "    const from = input instanceof Request ? input : { url: resolve(input) ?? String(input), method: 'GET', headers: undefined, body: undefined };\n"
    "    this.url = from.url; this.method = String(init.method ?? from.method).toUpperCase();\n"
    "    this.headers = new Headers(init.headers ?? from.headers); this.body = init.body ?? from.body; this.signal = init.signal;\n"
    "  }\n"
    "}\n"
    "const failure = (message, skipped) => { const e = new TypeError(message); if (skipped) define(e, { rcSkipped: true }); return e; };\n"
    "const send = (method, url, body) => {\n"
    "  if (url.startsWith('blob:')) {\n"
    "    const blob = objectAt(url);\n"
    "    return blob ? { status: 200, body: blob, type: blob.type, url } : { error: failure('Failed to fetch') };\n"
    "  }\n"
    "  const got = N.fetch(method, url, body == null || method === 'GET' || method === 'HEAD' ? null : textOf(body));\n"
    "  return got ? { status: got[0], body: got[1], type: got[2], url: got[3] || url } : { error: failure('Failed to fetch', got === false) };\n"
    "};\n"
    "function fetch(input, init) {\n"
    "  return new Promise((done, fail) => {\n"
    "    const request = new Request(input, init);\n"
    "    if (request.signal?.aborted) return fail(request.signal.reason);\n"
    "    const got = send(request.method, request.url, request.body);\n"
    "    if (got.error) return fail(got.error);\n"
    "    done(new Response(got.body, { status: got.status, url: got.url, headers: got.type ? { 'content-type': got.type } : {} }));\n"
    "  });\n"
    "}\n"
    "class XMLHttpRequest extends EventTarget {\n"
    "  #request; #type = '';\n"
    "  readyState = 0; status = 0; statusText = ''; responseText = ''; responseType = ''; response = ''; responseURL = ''; responseXML = null; timeout = 0; withCredentials = false;\n"
    "  upload = new EventTarget();\n"
    "  open(method, url, async = true) { this.#request = { method: String(method).toUpperCase(), url: resolve(url) ?? String(url), async }; this.#state(1); }\n"
    "  setRequestHeader() {} overrideMimeType() {}\n"
    "  getResponseHeader(name) { return String(name).toLowerCase() === 'content-type' && this.#type || null; }\n"
    "  getAllResponseHeaders() { return this.#type ? 'content-type: ' + this.#type + '\\r\\n' : ''; }\n"
    "  abort() { this.#request = null; }\n"
    "  #state(n) { this.readyState = n; fire(this, 'readystatechange'); }\n"
    "  send(body) {\n"
    "    const request = this.#request;\n"
    "    if (!request) throw new DOMException('open() was not called', 'InvalidStateError');\n"
    "    const run = () => {\n"
    "      if (this.#request !== request) return;\n"
    "      const got = send(request.method, request.url, body);\n"
    "      if (!got.error) {\n"
    "        this.status = got.status; this.responseText = this.response = textOf(got.body); this.responseURL = got.url; this.#type = got.type;\n"
    "        if (this.responseType === 'json') try { this.response = JSON.parse(this.responseText); } catch { this.response = null; }\n"
    "        if (this.responseType === 'arraybuffer') this.response = bytesOf(got.body).slice().buffer;\n"
    "        if (this.responseType === 'blob') this.response = new Blob([got.body], { type: got.type });\n"
    "        this.#state(2); this.#state(3);\n"
    "      }\n"
    "      this.#state(4); fire(this, got.error ? 'error' : 'load'); fire(this, 'loadend');\n"
    "    };\n"
    "    if (request.async) tasks.push(run); else run();\n"
    "  }\n"
    "}\n"
    "define(XMLHttpRequest, { UNSENT: 0, OPENED: 1, HEADERS_RECEIVED: 2, LOADING: 3, DONE: 4 });\n"
    "define(XMLHttpRequest.prototype, { DONE: 4 });\n",

    "const MAX_FIRED = 500, MAX_REPEATS = 20, MAX_FRAMES = 100;\n"
    "const timers = new Map();\n"
    "let lastTimer = 0, fired = 0, frames = 0, now = 0;\n"
    "function timer(fn, delay, args, every) {\n"
    "  const id = ++lastTimer, ms = Math.max(Number(delay) || 0, every ? 4 : 0);\n"
    "  timers.set(id, { at: now + ms, fn, args, every: every ? ms : 0, left: MAX_REPEATS });\n"
    "  return id;\n"
    "}\n"
    "function runTimer() {\n"
    "  let id = 0, next = null;\n"
    "  for (const [k, t] of timers) if (!next || t.at < next.at) { id = k; next = t; }\n"
    "  if (!next || fired >= MAX_FIRED || next.at > N.maxVirtualMs) return false;\n"
    "  fired++; N.clock(now = next.at);\n"
    "  if (next.every && --next.left > 0) next.at = now + next.every; else timers.delete(id);\n"
    "  if (typeof next.fn === 'function') guard(next.fn, window, ...next.args); else N.eval(String(next.fn), page.href);\n"
    "  return true;\n"
    "}\n"
    "const setTimeout = (fn, delay, ...args) => timer(fn, delay, args, false);\n"
    "const setInterval = (fn, delay, ...args) => timer(fn, delay, args, true);\n"
    "const clearTimeout = id => { timers.delete(Number(id)); };\n"
    "const requestAnimationFrame = fn => ++frames > MAX_FRAMES ? 0 : timer(() => fn(performance.now()), 16, [], false);\n"
    "class MessagePort extends EventTarget { postMessage(data) { setTimeout(() => fire(this.other, 'message', { data }), 0); } start() {} close() {} }\n"
    "class MessageChannel { constructor() { this.port1 = new MessagePort(); this.port2 = new MessagePort(); this.port1.other = this.port2; this.port2.other = this.port1; } }\n"
    "class Storage {\n"
    "  #map = new Map();\n"
    "  get length() { return this.#map.size; }\n"
    "  key(i) { return [...this.#map.keys()][i] ?? null; }\n"
    "  getItem(k) { return this.#map.get(String(k)) ?? null; }\n"
    "  setItem(k, v) { this.#map.set(String(k), String(v)); }\n"
    "  removeItem(k) { this.#map.delete(String(k)); }\n"
    "  clear() { this.#map.clear(); }\n"
    "}\n"
    "class SilentObserver { observe() {} unobserve() {} disconnect() {} takeRecords() { return []; } }\n"
    "class MutationObserver extends SilentObserver {}\n"
    "class ResizeObserver extends SilentObserver {}\n"
    "class IntersectionObserver extends SilentObserver {\n"
    "  #fn; constructor(fn) { super(); this.#fn = fn; }\n"
    "  observe(target) {\n"
    "    const rect = target.getBoundingClientRect();\n"
    "    setTimeout(() => this.#fn([{ target, isIntersecting: true, intersectionRatio: 1, boundingClientRect: rect, intersectionRect: rect, rootBounds: null, time: now }], this), 0);\n"
    "  }\n"
    "}\n"
    "const abort = (signal, reason = new DOMException('Aborted', 'AbortError')) => { if (signal.aborted) return; signal.aborted = true; signal.reason = reason; fire(signal, 'abort'); };\n"
    "class AbortSignal extends EventTarget {\n"
    "  aborted = false; reason;\n"
    "  throwIfAborted() { if (this.aborted) throw this.reason; }\n"
    "  static abort(reason) { const signal = new AbortSignal(); abort(signal, reason); return signal; }\n"
    "  static timeout(ms) { const signal = new AbortSignal(); setTimeout(() => abort(signal, new DOMException('The operation timed out', 'TimeoutError')), ms); return signal; }\n"
    "  static any(signals) { const any = new AbortSignal(); for (const s of signals) if (s.aborted) abort(any, s.reason); else s.addEventListener('abort', () => abort(any, s.reason)); return any; }\n"
    "}\n"
    "class AbortController { signal = new AbortSignal(); abort(reason) { abort(this.signal, reason); } }\n"
    "class TextEncoder { encoding = 'utf-8'; encode(s = '') { return Uint8Array.from(unescape(encodeURIComponent(String(s).toWellFormed())), c => c.charCodeAt(0)); } }\n"
    "class TextDecoder {\n"
    "  encoding = 'utf-8'; #rest = new Uint8Array(0);\n"
    "  decode(data, options) {\n"
    "    let bytes = data ? bytesOf(data) : new Uint8Array(0), cut = 0;\n"
    "    if (this.#rest.length) bytes = joinBytes([this.#rest, bytes]);\n"
    "    if (options?.stream) for (let i = 1; i <= 3 && i <= bytes.length; i++) {\n"
    "      const b = bytes[bytes.length - i];\n"
    "      if (b >= 0xc0 && (b >= 0xf0 ? 4 : b >= 0xe0 ? 3 : 2) > i) cut = i;\n"
    "      if (b >= 0xc0 || b < 0x80) break;\n"
    "    }\n"
    "    this.#rest = bytes.slice(bytes.length - cut);\n"
    "    bytes = bytes.subarray(0, bytes.length - cut);\n"
    "    let s = ''; for (let i = 0; i < bytes.length; i += 4096) s += String.fromCharCode(...bytes.subarray(i, i + 4096));\n"
    "    try { return decodeURIComponent(escape(s)); } catch { return s; }\n"
    "  }\n"
    "}\n",

    "const blobBytes = new WeakMap(), objectURLs = new Map();\n"
    "let lastObjectURL = 0;\n"
    "const isBinary = d => d instanceof Blob || d instanceof ArrayBuffer || ArrayBuffer.isView(d);\n"
    "const bytesOf = d => d instanceof Blob ? blobBytes.get(d) : d instanceof ArrayBuffer ? new Uint8Array(d)\n"
    "  : ArrayBuffer.isView(d) ? new Uint8Array(d.buffer, d.byteOffset, d.byteLength) : new TextEncoder().encode(String(d ?? ''));\n"
    "const textOf = d => isBinary(d) ? new TextDecoder().decode(bytesOf(d)) : String(d ?? '');\n"
    "const objectAt = u => u ? objectURLs.get(u.split('#')[0]) : undefined;\n"
    "function joinBytes(parts) { const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0)); let at = 0; for (const p of parts) { out.set(p, at); at += p.length; } return out; }\n"
    "class Blob {\n"
    "  constructor(parts = [], options) { blobBytes.set(this, joinBytes([...parts].map(bytesOf))); this.type = String(options?.type ?? '').toLowerCase(); }\n"
    "  get size() { return bytesOf(this).length; }\n"
    "  slice(start = 0, end = this.size, type = '') { return new Blob([bytesOf(this).slice(start, end)], { type }); }\n"
    "  async text() { return textOf(this); } async bytes() { return bytesOf(this).slice(); } async arrayBuffer() { return bytesOf(this).slice().buffer; }\n"
    "  stream() { return streamOf(this); }\n"
    "}\n"
    "class File extends Blob { constructor(parts, name, options) { super(parts, options); this.name = String(name); this.lastModified = options?.lastModified ?? Date.now(); } }\n"
    "class FileReader extends EventTarget {\n"
    "  readyState = 0; result = null; error = null;\n"
    "  #read(blob, convert) {\n"
    "    if (!(blob instanceof Blob)) throw new TypeError('parameter 1 is not of type \\'Blob\\'');\n"
    "    this.readyState = 1;\n"
    "    tasks.push(() => { if (this.readyState !== 1) return; this.result = convert(bytesOf(blob)); this.readyState = 2; fire(this, 'load'); fire(this, 'loadend'); });\n"
    "  }\n"
    "  readAsText(blob) { this.#read(blob, textOf); } readAsArrayBuffer(blob) { this.#read(blob, b => b.slice().buffer); }\n"
    "  readAsDataURL(blob) { this.#read(blob, b => 'data:' + (blob.type || 'application/octet-stream') + ';base64,' + b.toBase64()); }\n"
    "  abort() { this.readyState = 2; }\n"
    "}\n"
    "function structuredClone(value) {\n"
    "  const seen = new Map();\n"
    "  const copy = v => {\n"
    "    if (typeof v !== 'object' && typeof v !== 'function' && typeof v !== 'symbol' || v === null) return v;\n"
    "    if (seen.has(v)) return seen.get(v);\n"
    "    const keep = c => { seen.set(v, c); return c; };\n"
    "    if (v instanceof Blob) return v;\n"
    "    if (typeof v !== 'object' || v instanceof EventTarget || v instanceof Promise || v instanceof WeakMap || v instanceof WeakSet)\n"
    "      throw new DOMException('The object could not be cloned', 'DataCloneError');\n"
    "    if (v instanceof Date) return keep(new Date(v));\n"
    "    if (v instanceof RegExp) return keep(new RegExp(v.source, v.flags));\n"
    "    if (v instanceof ArrayBuffer) return keep(v.slice(0));\n"
    "    if (v instanceof DataView) return keep(new DataView(copy(v.buffer), v.byteOffset, v.byteLength));\n"
    "    if (ArrayBuffer.isView(v)) return keep(new v.constructor(copy(v.buffer), v.byteOffset, v.length));\n"
    "    if (v instanceof Boolean || v instanceof Number || v instanceof String) return keep(Object(v.valueOf()));\n"
    "    if (v instanceof Map) { const c = keep(new Map()); for (const [k, x] of v) c.set(copy(k), copy(x)); return c; }\n"
    "    if (v instanceof Set) { const c = keep(new Set()); for (const x of v) c.add(copy(x)); return c; }\n"
    "    if (v instanceof Error) { const c = keep(new ({ EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError }[v.name] ?? Error)(v.message)); if ('cause' in v) define(c, { cause: copy(v.cause) }); return c; }\n"
    "    const c = keep(Array.isArray(v) ? new Array(v.length) : {});\n"
    "    for (const k of Object.keys(v)) c[k] = copy(v[k]);\n"
    "    return c;\n"
    "  };\n"
    "  return copy(value);\n"
    "}\n",

    "class ReadableStreamDefaultReader { constructor(stream) { return stream.getReader(); } }\n"
    "class ReadableStream {\n"
    "  #source; #queue = []; #waiting = []; #state = 'readable'; #error; #started; #pulling = false; #again = false; #ended = Promise.withResolvers();\n"
    "  locked = false;\n"
    "  #controller = {\n"
    "    desired: () => this.#state === 'readable' ? 1 - this.#queue.length : this.#state === 'closed' ? 0 : null,\n"
    "    get desiredSize() { return this.desired(); }, byobRequest: null,\n"
    "    enqueue: value => { if (this.#state !== 'readable' || this.closing) throw new TypeError('The stream is closed'); const next = this.#waiting.shift(); if (next) next.resolve({ value, done: false }); else this.#queue.push(value); },\n"
    "    close: () => { if (this.#state !== 'readable' || this.closing) throw new TypeError('The stream is closed'); this.closing = true; if (!this.#queue.length) this.#finish(); },\n"
    "    error: e => { if (this.#state !== 'readable') return; this.#state = 'errored'; this.#error = e; this.#queue = []; for (const w of this.#waiting.splice(0)) w.reject(e); this.#ended.reject(e); },\n"
    "  };\n"
    "  constructor(source) {\n"
    "    Object.defineProperty(this, 'closing', { value: false, writable: true }); this.#ended.promise.catch(noop); this.#source = source ?? {};\n"
    "    const c = this.#controller; this.#started = Promise.resolve(this.#source.start?.(c)); this.#started.catch(c.error);\n"
    "  }\n"
    "  #finish() { this.#state = 'closed'; for (const w of this.#waiting.splice(0)) w.resolve({ value: undefined, done: true }); this.#ended.resolve(); }\n"
    "  #pull() {\n"
    "    if (this.#pulling) { this.#again = true; return; }\n"
    "    if (!this.#source.pull || this.#state !== 'readable' || this.closing) return;\n"
    "    this.#pulling = true;\n"
    "    this.#started.then(() => this.#source.pull(this.#controller)).then(() => { this.#pulling = false; if (this.#again && this.#waiting.length) { this.#again = false; this.#pull(); } }).catch(this.#controller.error);\n"
    "  }\n"
    "  #read() {\n"
    "    if (this.#queue.length) { const value = this.#queue.shift(); if (this.closing && !this.#queue.length) this.#finish(); return Promise.resolve({ value, done: false }); }\n"
    "    if (this.#state === 'closed') return Promise.resolve({ value: undefined, done: true });\n"
    "    if (this.#state === 'errored') return Promise.reject(this.#error);\n"
    "    const next = Promise.withResolvers(); this.#waiting.push(next); this.#pull(); return next.promise;\n"
    "  }\n"
    "  async #cancel(reason) { if (this.#state !== 'readable') return; this.#queue = []; this.#finish(); await this.#source.cancel?.(reason); }\n"
    "  getReader() {\n"
    "    if (this.locked) throw new TypeError('The stream is locked'); this.locked = true; let open = true;\n"
    "    const released = () => Promise.reject(new TypeError('The reader was released'));\n"
    "    return Object.assign(Object.create(ReadableStreamDefaultReader.prototype), {\n"
    "      closed: this.#ended.promise, read: () => open ? this.#read() : released(),\n"
    "      cancel: reason => open ? this.#cancel(reason) : released(), releaseLock: () => { if (open) open = this.locked = false; },\n"
    "    });\n"
    "  }\n"
    "  cancel(reason) { return this.locked ? Promise.reject(new TypeError('The stream is locked')) : this.#cancel(reason); }\n"
    "  tee() {\n"
    "    const reader = this.getReader(), out = [];\n"
    "    const pull = () => reader.read().then(({ value, done }) => { for (const c of out) if (done) c.close(); else c.enqueue(value); }, e => { for (const c of out) c.error(e); });\n"
    "    return [0, 1].map(() => new ReadableStream({ start(c) { out.push(c); }, pull }));\n"
    "  }\n"
    "  async pipeTo(dest) {\n"
    "    const reader = this.getReader(), writer = dest.getWriter();\n"
    "    try { for (let step; !(step = await reader.read()).done;) await writer.write(step.value); await writer.close(); }\n"
    "    catch (e) { writer.abort(e).catch(noop); reader.cancel(e).catch(noop); throw e; }\n"
    "    finally { reader.releaseLock(); writer.releaseLock(); }\n"
    "  }\n"
    "  pipeThrough({ writable, readable }) { this.pipeTo(writable).catch(noop); return readable; }\n"
    "  async *[Symbol.asyncIterator]() { const reader = this.getReader(); try { for (let step; !(step = await reader.read()).done;) yield step.value; } finally { reader.releaseLock(); } }\n"
    "  static from(items) { const it = items[Symbol.asyncIterator]?.() ?? items[Symbol.iterator](); return new ReadableStream({ async pull(c) { const { value, done } = await it.next(); if (done) c.close(); else c.enqueue(await value); } }); }\n"
    "}\n"
    "class WritableStream {\n"
    "  #sink; #last; #ended = Promise.withResolvers(); locked = false;\n"
    "  constructor(sink) { this.#sink = sink ?? {}; this.#ended.promise.catch(noop); this.#last = Promise.resolve(this.#sink.start?.({ error: e => { this.#last = Promise.reject(e); this.#last.catch(noop); } })); this.#last.catch(noop); }\n"
    "  #then(step) { const done = this.#last.then(step); this.#last = done; done.catch(this.#ended.reject); return done; }\n"
    "  getWriter() {\n"
    "    if (this.locked) throw new TypeError('The stream is locked'); this.locked = true;\n"
    "    return { ready: Promise.resolve(), closed: this.#ended.promise, desiredSize: 1,\n"
    "      write: chunk => this.#then(() => this.#sink.write?.(chunk)), close: () => this.#then(() => this.#sink.close?.()).then(this.#ended.resolve),\n"
    "      abort: async reason => { this.#ended.reject(reason); await this.#sink.abort?.(reason); }, releaseLock: () => { this.locked = false; } };\n"
    "  }\n"
    "}\n"
    "class TransformStream {\n"
    "  constructor(transformer = {}) {\n"
    "    let out; this.readable = new ReadableStream({ start(c) { out = c; } });\n"
    "    const c = { get desiredSize() { return out.desiredSize; }, enqueue: v => out.enqueue(v), error: e => out.error(e), terminate: () => out.close() };\n"
    "    this.writable = new WritableStream({ start: () => transformer.start?.(c), write: chunk => transformer.transform ? transformer.transform(chunk, c) : c.enqueue(chunk),\n"
    "      close: async () => { await transformer.flush?.(c); out.close(); }, abort: e => out.error(e) });\n"
    "  }\n"
    "}\n"
    "class TextDecoderStream extends TransformStream { constructor(label) { const d = new TextDecoder(label); super({ transform(c, o) { const s = d.decode(c, { stream: true }); if (s) o.enqueue(s); }, flush(o) { const s = d.decode(); if (s) o.enqueue(s); } }); this.encoding = d.encoding; } }\n"
    "class TextEncoderStream extends TransformStream { encoding = 'utf-8'; constructor() { super({ transform: (c, o) => o.enqueue(new TextEncoder().encode(c)) }); } }\n"
    "const streamOf = body => new ReadableStream({ start(c) { const b = bytesOf(body); if (b.length) c.enqueue(b.slice()); c.close(); } });\n",

    "class Window extends EventTarget {}\n"
    "Object.setPrototypeOf(window, Window.prototype);\n"
    "define(window, {\n"
    "  window, self: window, top: window, parent: window, frames: window, frameElement: null, opener: null, closed: false, name: '', length: 0,\n"
    "  document, history, navigator: { userAgent: N.userAgent, appName: 'Netscape', appVersion: N.userAgent.replace(/^Mozilla\\//, ''), product: 'Gecko', vendor: 'Google Inc.',\n"
    "    platform: 'Linux x86_64', language: 'en-US', languages: ['en-US', 'en'], onLine: true, cookieEnabled: true, hardwareConcurrency: 4, maxTouchPoints: 0, plugins: [], mimeTypes: [],\n"
    "    sendBeacon: () => true, javaEnabled: () => false },\n"
    "  console: Object.fromEntries(['log', 'info', 'warn', 'error', 'debug', 'trace', 'dir', 'table', 'group', 'groupCollapsed', 'groupEnd', 'time', 'timeEnd', 'timeLog', 'assert', 'count', 'clear'].map(k => [k, noop])),\n"
    "  localStorage: new Storage(), sessionStorage: new Storage(),\n"
    "  innerWidth: 1280, innerHeight: 720, outerWidth: 1280, outerHeight: 720, devicePixelRatio: 1, scrollX: 0, scrollY: 0, pageXOffset: 0, pageYOffset: 0, screenX: 0, screenY: 0,\n"
    "  screen: { width: 1280, height: 720, availWidth: 1280, availHeight: 720, colorDepth: 24, pixelDepth: 24, orientation: { type: 'landscape-primary', angle: 0 } },\n"
    "  scroll: noop, scrollTo: noop, scrollBy: noop, alert: noop, confirm: () => false, prompt: () => null, open: () => null, close: noop, print: noop, stop: noop, focus: noop, blur: noop, getSelection: () => null,\n"
    "  postMessage: data => { setTimeout(() => fire(window, 'message', { data, origin: page.origin, source: window }), 0); },\n"
    "  matchMedia: media => ({ media, matches: false, addListener: noop, removeListener: noop, addEventListener: noop, removeEventListener: noop }),\n"
    "  getComputedStyle: el => new Proxy(el.style, { get: (style, k) => k === 'getPropertyValue' ? p => style.getPropertyValue(p) || (p === 'display' ? 'block' : '') : style[k] || (k === 'display' ? 'block' : '') }),\n"
    "  crypto: { getRandomValues: a => { for (let i = 0; i < a.length; i++) a[i] = Math.random() * 2 ** 32; return a; },\n"
    "    randomUUID: () => '10000000-1000-4000-8000-100000000000'.replace(/[018]/g, c => (+c ^ Math.random() * 16 >> +c / 4).toString(16)) },\n"
    "  CSS: { escape: cssEscape, supports: () => false },\n"
    "  customElements: { define: noop, get: noop, upgrade: noop, whenDefined: () => new Promise(noop) },\n"
    "  NodeFilter: { FILTER_ACCEPT: 1, FILTER_REJECT: 2, FILTER_SKIP: 3, SHOW_ALL: 0xffffffff, SHOW_ELEMENT: 1, SHOW_TEXT: 4, SHOW_COMMENT: 128 },\n"
    "  setTimeout, setInterval, clearTimeout, clearInterval: clearTimeout, requestAnimationFrame, cancelAnimationFrame: clearTimeout,\n"
    "  requestIdleCallback: fn => timer(fn, 1, [{ didTimeout: false, timeRemaining: () => 50 }], false), cancelIdleCallback: clearTimeout,\n"
    "  setImmediate: (fn, ...args) => timer(fn, 0, args, false), clearImmediate: clearTimeout,\n"
    "  fetch, XMLHttpRequest, Headers, Request, Response, FormData, URL, URLSearchParams, AbortController, AbortSignal, TextEncoder, TextDecoder, MessageChannel, MessagePort,\n"
    "  ReadableStream, ReadableStreamDefaultReader, WritableStream, TransformStream, TextDecoderStream, TextEncoderStream, Blob, File, FileReader, structuredClone,\n"
    "  EventTarget, Event, ...eventClasses, Node, NodeList, HTMLCollection: NodeList, CharacterData, Text, Comment, DocumentFragment, Element, HTMLElement, ...tagClasses, SVGElement, SVGAnimatedString: class SVGAnimatedString {}, Document, HTMLDocument,\n"
    "  DOMTokenList, DOMParser, XMLSerializer, Storage, Window, MutationObserver, ResizeObserver, IntersectionObserver,\n"
    "  Image: function Image(width, height) { const el = document.createElement('img'); if (width !== undefined) el.width = width; if (height !== undefined) el.height = height; return el; },\n"
    "});\n"
    "performance.timing ?""?= { navigationStart: performance.timeOrigin, domLoading: performance.timeOrigin, responseStart: performance.timeOrigin };\n"
    "for (const k of ['mark', 'measure', 'clearMarks', 'clearMeasures']) performance[k] ?""?= noop;\n"
    "for (const k of ['getEntries', 'getEntriesByType', 'getEntriesByName']) performance[k] ?""?= () => [];\n"
    "window.queueMicrotask ?""?= fn => { Promise.resolve().then(() => guard(fn, undefined)); };\n"
    "accessor(window, 'location', () => location, navigate);\n",

    "const boot = [], tasks = [];\n"
    "let loaded = false;\n"
    "const javascript = /^(|module|(text|application)\\/(x-)?(java|ecma)script)$/i;\n"
    "const scriptType = s => (N.attr(s, 'type') ?? '').split(';')[0].trim().toLowerCase();\n"
    "const allowed = url => !N.shouldSkipUrl(url) && (N.crossOriginScripts || new URL(url).origin === page.origin);\n"
    "function runScript(s) {\n"
    "  const type = scriptType(s);\n"
    "  if (type === 'importmap') return guard(readImportMap, undefined, N.textOf(s));\n"
    "  if (!javascript.test(type) || N.attr(s, 'nomodule') !== null) return;\n"
    "  const src = N.attr(s, 'src'), module = type === 'module';\n"
    "  let code = '', name = module ? baseURL() : page.href;\n"
    "  if (src !== null) {\n"
    "    name = resolve(src);\n"
    "    const blob = objectAt(name);\n"
    "    if (blob) code = textOf(blob);\n"
    "    else if (module && name) return void N.importModule(name).then(() => fire(s, 'load'), e => { N.report(e); fire(s, 'error'); });\n"
    "    else {\n"
    "      const got = name && (allowed(name) ? N.fetch('GET', name, null) : N.skipped());\n"
    "      if (!got || got[0] >= 400) return void fire(s, 'error');\n"
    "      code = got[1];\n"
    "    }\n"
    "  } else code = N.textOf(s);\n"
    "  const outer = currentScript;\n"
    "  currentScript = module ? null : s;\n"
    "  writeAfter = null;\n"
    "  if (module) N.evalModule(code, name); else N.eval(code, name);\n"
    "  flushWrites();\n"
    "  currentScript = outer;\n"
    "  if (src !== null) fire(s, 'load');\n"
    "}\n"
    "const importMap = new Map();\n"
    "function readImportMap(json) { for (const [k, v] of Object.entries(JSON.parse(json).imports ?? {})) if (!importMap.has(k)) importMap.set(k, resolve(v)); }\n"
    "function resolveModule(base, name) {\n"
    "  const relative = /^\\.{0,2}\\//.test(name), from = URL.canParse(base) ? base : baseURL();\n"
    "  const key = relative ? new URL(name, from).href : name;\n"
    "  const prefix = importMap.has(key) ? key : [...importMap.keys()].filter(k => k.endsWith('/') && key.startsWith(k)).sort((a, b) => b.length - a.length)[0];\n"
    "  const url = prefix ? new URL(key.slice(prefix.length), importMap.get(prefix)).href : key;\n"
    "  if (!URL.canParse(url)) throw new TypeError('Failed to resolve module specifier \"' + name + '\"');\n"
    "  if (!allowed(url)) { N.skipped(); throw failure('Failed to fetch dynamically imported module: ' + url, true); }\n"
    "  return new URL(url).href;\n"
    "}\n"
    "const scripts = N.find(document, 'script', 0);\n"
    "const deferred = s => N.attr(s, 'type')?.toLowerCase() === 'module' || N.attr(s, 'defer') !== null && N.attr(s, 'src') !== null;\n"
    "for (const s of [...scripts.filter(s => !deferred(s)), ...scripts.filter(deferred)]) boot.push(() => runScript(s));\n"
    "boot.push(() => { ready = 'interactive'; fire(document, 'readystatechange'); fire(document, 'DOMContentLoaded', { bubbles: true }); });\n"
    "function load() {\n"
    "  loaded = true; ready = 'complete'; fire(document, 'readystatechange');\n"
    "  const body = document.body, inline = body && N.attr(body, 'onload');\n"
    "  fire(window, 'load');\n"
    "  if (inline) N.eval('(function (event) {' + inline + '\\n}).call(document.body)', page.href);\n"
    "  else if (typeof body?.onload === 'function') guard(body.onload, window, new Event('load'));\n"
    "  fire(window, 'pageshow');\n"
    "}\n"
    "const turn = () => {\n"
    "  if (left) return false;\n"
    "  if (boot.length) boot.shift()();\n"
    "  else if (tasks.length) tasks.shift()();\n"
    "  else if (!loaded) load();\n"
    "  else return runTimer();\n"
    "  return true;\n"
    "};\n"
    "return [turn, resolveModule];\n"
    "})\n"
};

/* ---- Engine lifecycle & entry point ---- */

static void engine_cleanup(RcJsEngine *e) {
    if (e->ctx) {
        for (size_t i = 0; i < e->rej_count; i++) {
            JS_FreeValue(e->ctx, e->rejections[i].promise);
            JS_FreeValue(e->ctx, e->rejections[i].reason);
        }
        free(e->rejections);
        e->rejections = NULL;
        e->rej_count = 0;

        for (size_t i = 0; i < RC_PROTO_COUNT; i++) {
            JS_FreeValue(e->ctx, e->protos[i]);
            e->protos[i] = JS_UNDEFINED;
        }
        JS_FreeValue(e->ctx, e->step);
        JS_FreeValue(e->ctx, e->resolve_module);
        e->step = JS_UNDEFINED;
        e->resolve_module = JS_UNDEFINED;

        for (RcJsNode *n = e->all_nodes; n; n = n->all_next) {
            if (!JS_IsUndefined(n->js_obj)) {
                JS_SetOpaque(n->js_obj, NULL);
                JS_FreeValue(e->ctx, n->js_obj);
                n->js_obj = JS_UNDEFINED;
            }
        }
        JS_FreeContext(e->ctx);
        e->ctx = NULL;
    }
    if (e->rt) {
        JS_FreeRuntime(e->rt);
        e->rt = NULL;
    }
    RcJsNode *n = e->all_nodes;
    while (n) {
        RcJsNode *next = n->all_next;
        free(n->name);
        free(n->data);
        for (size_t i = 0; i < n->attr_count; i++) {
            free(n->attrs[i].name);
            free(n->attrs[i].value);
        }
        free(n->attrs);
        free(n);
        n = next;
    }
    e->all_nodes = NULL;
    for (size_t i = 0; i < e->mod_count; i++) free(e->modules[i]);
    free(e->modules);
    for (size_t i = 0; i < e->cookie_count; i++) {
        free(e->cookies[i].name);
        free(e->cookies[i].line);
    }
    free(e->navigation);
    free(e->first_error);
    free(e->first_fatal);
    free(e->base_url);
}

static pthread_once_t prelude_bc_once = PTHREAD_ONCE_INIT;
static uint8_t *prelude_bc = NULL;
static size_t prelude_bc_len = 0;

static void init_prelude_bytecode(void) {
    RcStrBuf prelude = {0};
    for (size_t i = 0; i < sizeof(PRELUDE_PARTS) / sizeof(PRELUDE_PARTS[0]); i++) {
        if (!sb_append_str(&prelude, PRELUDE_PARTS[i])) {
            sb_free(&prelude);
            return;
        }
    }
    JSRuntime *rt = JS_NewRuntime();
    if (!rt) {
        sb_free(&prelude);
        return;
    }
    JSContext *ctx = JS_NewContext(rt);
    if (!ctx) {
        JS_FreeRuntime(rt);
        sb_free(&prelude);
        return;
    }
    JSValue obj = JS_Eval(ctx, prelude.data, prelude.len, "prelude",
                          JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY);
    sb_free(&prelude);
    if (!JS_IsException(obj)) {
        size_t len = 0;
        uint8_t *bc = JS_WriteObject(ctx, &len, obj, JS_WRITE_OBJ_BYTECODE);
        if (bc) {
            if (len > 0) {
                uint8_t *copy = (uint8_t *)malloc(len);
                if (copy) {
                    memcpy(copy, bc, len);
                    prelude_bc = copy;
                    prelude_bc_len = len;
                }
            }
            js_free(ctx, bc);
        }
    }
    JS_FreeValue(ctx, obj);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static bool engine_boot(RcJsEngine *e, const char *base_url, size_t base_url_len) {
    JSContext *ctx = e->ctx;
    JSValue api = JS_NewObject(ctx);
    if (JS_IsException(api)) return false;

    for (size_t i = 0; i < sizeof(RC_NATIVES) / sizeof(RC_NATIVES[0]); i++) {
        JSValue fn = JS_NewCFunction(ctx, RC_NATIVES[i].fn, RC_NATIVES[i].name, RC_NATIVES[i].arity);
        if (JS_IsException(fn) || JS_SetPropertyStr(ctx, api, RC_NATIVES[i].name, fn) < 0) {
            JS_FreeValue(ctx, fn);
            JS_FreeValue(ctx, api);
            return false;
        }
    }

    JSValue doc_val = wrap_node(e, e->doc);
    JSValue url_val = JS_NewStringLen(ctx, base_url, base_url_len);
    const char *ua = (e->opts && e->opts->user_agent && e->opts->user_agent_len > 0)
                         ? e->opts->user_agent
                         : "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    size_t ualen = (e->opts && e->opts->user_agent && e->opts->user_agent_len > 0)
                       ? e->opts->user_agent_len
                       : strlen(ua);
    JSValue ua_val = JS_NewStringLen(ctx, ua, ualen);
    JSValue mvm_val = JS_NewUint32(ctx, e->max_virtual_ms);
    JSValue cos_val = JS_NewBool(ctx, e->opts && e->opts->cross_origin_scripts);

    if (JS_IsException(doc_val) || JS_IsException(url_val) || JS_IsException(ua_val) ||
        JS_SetPropertyStr(ctx, api, "document", doc_val) < 0 ||
        JS_SetPropertyStr(ctx, api, "url", url_val) < 0 ||
        JS_SetPropertyStr(ctx, api, "userAgent", ua_val) < 0 ||
        JS_SetPropertyStr(ctx, api, "maxVirtualMs", mvm_val) < 0 ||
        JS_SetPropertyStr(ctx, api, "crossOriginScripts", cos_val) < 0) {
        JS_FreeValue(ctx, api);
        return false;
    }

    JSValue main_fn = JS_UNDEFINED;
    pthread_once(&prelude_bc_once, init_prelude_bytecode);
    if (prelude_bc && prelude_bc_len > 0) {
        JSValue obj = JS_ReadObject(ctx, prelude_bc, prelude_bc_len, JS_READ_OBJ_BYTECODE);
        if (!JS_IsException(obj)) {
            main_fn = JS_EvalFunction(ctx, obj);
        } else {
            JS_FreeValue(ctx, JS_GetException(ctx));
        }
    }
    if (JS_IsUndefined(main_fn)) {
        RcStrBuf prelude = {0};
        for (size_t i = 0; i < sizeof(PRELUDE_PARTS) / sizeof(PRELUDE_PARTS[0]); i++) {
            if (!sb_append_str(&prelude, PRELUDE_PARTS[i])) {
                sb_free(&prelude);
                JS_FreeValue(ctx, api);
                e->out_of_memory = 1;
                return false;
            }
        }
        main_fn = JS_Eval(ctx, prelude.data, prelude.len, "prelude", JS_EVAL_TYPE_GLOBAL);
        sb_free(&prelude);
    }
    if (JS_IsException(main_fn)) {
        JS_FreeValue(ctx, main_fn);
        JS_FreeValue(ctx, api);
        return false;
    }

    JSValue global = JS_GetGlobalObject(ctx);
    JSValue call_args[2] = {api, global};
    JSValue entry = JS_Call(ctx, main_fn, JS_UNDEFINED, 2, call_args);
    JS_FreeValue(ctx, main_fn);
    JS_FreeValue(ctx, global);
    JS_FreeValue(ctx, api);
    if (JS_IsException(entry)) return false;

    e->step = JS_GetPropertyUint32(ctx, entry, 0);
    e->resolve_module = JS_GetPropertyUint32(ctx, entry, 1);
    JS_FreeValue(ctx, entry);
    if (JS_IsException(e->step) || JS_IsException(e->resolve_module)) return false;
    return true;
}

static void count_added_nodes(RcJsNode *doc, size_t *out_nodes, size_t *out_text) {
    *out_nodes = 0;
    *out_text = 0;
    RcJsNode *body = NULL;
    for (RcJsNode *h = doc->first_child; h; h = h->next_sibling) {
        if (h->type == RC_NODE_ELEMENT && h->name && ascii_ieq_cstr(h->name, h->name_len, "html")) {
            for (RcJsNode *c = h->first_child; c; c = c->next_sibling) {
                if (c->type == RC_NODE_ELEMENT && c->name && ascii_ieq_cstr(c->name, c->name_len, "body")) {
                    body = c;
                    break;
                }
            }
            break;
        }
    }
    if (!body) body = doc;

    for (RcJsNode *n = node_following(body, body); n; n = node_following(n, body)) {
        if (n->type != RC_NODE_TEXT || n->is_original) continue;
        RcJsNode *p = n->parent;
        if (!p) continue;
        if (p->type == RC_NODE_ELEMENT && p->name) {
            static const char *const ignored[] = {
                "script", "style", "noscript", "template", "iframe", "title"
            };
            if (tag_in_list(p->name, p->name_len, ignored, sizeof(ignored) / sizeof(ignored[0]))) {
                continue;
            }
        }
        size_t s = 0, e = n->data_len;
        while (s < e && is_html_ws(n->data[s])) s++;
        while (e > s && is_html_ws(n->data[e - 1])) e--;
        if (e == s) continue;

        *out_text += (e - s);
        *out_nodes += 1;
        for (RcJsNode *at = p; at; at = at->parent) {
            if (at->is_original || at->counted) break;
            at->counted = 1;
            *out_nodes += 1;
        }
    }
}

int rc_js_sandbox_run(
    const char *html,
    size_t html_len,
    const char *base_url,
    size_t base_url_len,
    const RcJsRunOpts *opts,
    RcJsRunResult *out
) {
    if (!out) return -1;
    memset(out, 0, sizeof(*out));

    RcJsEngine engine;
    memset(&engine, 0, sizeof(engine));
    for (size_t i = 0; i < RC_PROTO_COUNT; i++) engine.protos[i] = JS_UNDEFINED;
    engine.step = JS_UNDEFINED;
    engine.resolve_module = JS_UNDEFINED;
    engine.opts = opts;
    engine.memory_limit = (opts && opts->memory_limit > 0) ? opts->memory_limit : RC_DEFAULT_MEM_LIMIT;
    size_t stack_limit = (opts && opts->stack_limit > 0) ? opts->stack_limit : RC_DEFAULT_STACK_LIMIT;
    uint32_t timeout_ms = (opts && opts->timeout_ms > 0) ? opts->timeout_ms : RC_DEFAULT_TIMEOUT_MS;
    engine.max_subrequests = (opts && opts->max_subrequests > 0) ? opts->max_subrequests : RC_DEFAULT_MAX_SUBREQ;
    engine.max_virtual_ms = (opts && opts->max_virtual_ms > 0) ? opts->max_virtual_ms : RC_DEFAULT_VIRTUAL_MS;
    const char *eff_url = (base_url && base_url_len > 0) ? base_url : "https://localhost/";
    size_t eff_url_len = (base_url && base_url_len > 0) ? base_url_len : strlen(eff_url);
    engine.base_url = rc_strdup_len(eff_url, eff_url_len);

    engine.doc = node_alloc(&engine, RC_NODE_DOCUMENT, RC_NS_HTML, 1);
    if (!engine.doc) {
        out->status = RC_JS_ERR_OOM;
        engine_cleanup(&engine);
        return -1;
    }
    if (!parse_html_into(&engine, engine.doc, html ? html : "", html_len, false, 1)) {
        out->status = RC_JS_ERR_OOM;
        engine_cleanup(&engine);
        return -1;
    }

    JSRuntimeOptions rt_opts;
    memset(&rt_opts, 0, sizeof(rt_opts));
    rt_opts.version = JS_RUNTIME_OPTIONS_VERSION;
    rt_opts.realtime_clock = rc_realtime_clock;
    rt_opts.monotonic_clock = rc_monotonic_clock;
    rt_opts.clock_opaque = &engine;

    engine.rt = JS_NewRuntime3(&rt_opts);
    if (!engine.rt) {
        out->status = RC_JS_ERR_INIT;
        engine_cleanup(&engine);
        return -1;
    }
    JS_SetMemoryLimit(engine.rt, engine.memory_limit);
    JS_SetGCThreshold(engine.rt, engine.memory_limit / 8);
    JS_SetMaxStackSize(engine.rt, stack_limit);
    JS_SetCanBlock(engine.rt, false);
    JS_SetInterruptHandler(engine.rt, rc_interrupt_cb, &engine);
    JS_SetHostPromiseRejectionTracker(engine.rt, rc_promise_rejected, &engine);
    JS_SetModuleLoaderFunc(engine.rt, rc_normalize_module, rc_load_module, &engine);

    engine.ctx = JS_NewContext(engine.rt);
    if (!engine.ctx) {
        out->status = RC_JS_ERR_INIT;
        engine_cleanup(&engine);
        return -1;
    }
    if (JS_AddIntrinsicDOMException(engine.ctx) != 0) {
        out->status = RC_JS_ERR_INIT;
        engine_cleanup(&engine);
        return -1;
    }
    JS_SetContextOpaque(engine.ctx, &engine);
    engine.deadline_ns = monotonic_ns() + (int64_t)timeout_ms * 1000000LL;

    JS_NewClassID(engine.rt, &engine.node_class);
    JSClassDef node_cls_def = {
        .class_name = "Node",
        .finalizer = NULL,
        .gc_mark = NULL,
        .call = NULL,
        .exotic = NULL,
    };
    if (JS_NewClass(engine.rt, engine.node_class, &node_cls_def) != 0) {
        out->status = RC_JS_ERR_INIT;
        engine_cleanup(&engine);
        return -1;
    }

    if (!engine_boot(&engine, eff_url, eff_url_len)) {
        report_exception(&engine, engine.ctx);
        out->status = engine.timed_out ? RC_JS_ERR_TIMEOUT : (engine.out_of_memory ? RC_JS_ERR_OOM : RC_JS_ERR_INIT);
        engine_cleanup(&engine);
        return -1;
    }

    for (;;) {
        JSValue more = JS_Call(engine.ctx, engine.step, JS_UNDEFINED, 0, NULL);
        bool more_is_exc = JS_IsException(more);
        int keep_going = 0;
        if (more_is_exc) {
            report_exception(&engine, engine.ctx);
        } else {
            keep_going = JS_ToBool(engine.ctx, more);
            if (keep_going < 0) {
                report_exception(&engine, engine.ctx);
                keep_going = 0;
            }
        }
        JS_FreeValue(engine.ctx, more);

        for (;;) {
            JSContext *job_ctx = NULL;
            int jr = JS_ExecutePendingJob(engine.rt, &job_ctx);
            if (jr == 0) break;
            if (jr < 0) {
                report_exception(&engine, job_ctx ? job_ctx : engine.ctx);
                if (engine_expired(&engine) || engine.out_of_memory) break;
            } else if (engine_expired(&engine)) {
                break;
            }
        }

        report_rejections(&engine, engine.ctx);

        if (engine_expired(&engine)) {
            out->status = RC_JS_ERR_TIMEOUT;
            engine_cleanup(&engine);
            return -1;
        }
        if (engine.out_of_memory) {
            out->status = RC_JS_ERR_OOM;
            engine_cleanup(&engine);
            return -1;
        }
        if (!more_is_exc && keep_going == 0) break;
    }

    size_t out_cap = engine.memory_limit < RC_MAX_SERIALIZE_BYTES ? engine.memory_limit : RC_MAX_SERIALIZE_BYTES;
    RcStrBuf raw_html = {.max_len = out_cap};
    RcStrBuf clean_html = {.max_len = out_cap};
    if (!serialize_node(engine.doc, true, &raw_html, 0) ||
        !sanitize_utf8(raw_html.data ? raw_html.data : "", raw_html.len, &clean_html)) {
        sb_free(&raw_html);
        sb_free(&clean_html);
        out->status = RC_JS_ERR_OOM;
        engine_cleanup(&engine);
        return -1;
    }
    sb_free(&raw_html);

    count_added_nodes(engine.doc, &out->nodes_added, &out->text_added);
    out->status = RC_JS_OK;
    out->html = clean_html.data;
    out->html_len = clean_html.len;
    out->scripts_executed = engine.scripts_executed;
    out->scripts_skipped = engine.scripts_skipped;
    out->exceptions = engine.exceptions;
    out->has_fatal_exception = (engine.has_fatal || (engine.missing_calls > 0 && engine.scripts_skipped == 0)) ? 1 : 0;
    out->subrequests = engine.subrequests;
    out->subrequests_failed = engine.subrequests_failed;
    out->virtual_ms = engine.virtual_ms;

    if (engine.navigation) {
        out->navigation_url = engine.navigation;
        out->navigation_url_len = strlen(engine.navigation);
        engine.navigation = NULL;
    }
    const char *err_src = engine.first_fatal ? engine.first_fatal : engine.first_error;
    if (err_src) {
        out->first_error_len = strlen(err_src);
        out->first_error = rc_strdup_len(err_src, out->first_error_len);
    }
    if (engine.cookie_count > 0) {
        RcStrBuf cbuf = {0};
        for (size_t i = 0; i < engine.cookie_count; i++) {
            if (i > 0) sb_append_c(&cbuf, '\n');
            sb_append_str(&cbuf, engine.cookies[i].line);
        }
        out->cookies_written = cbuf.data;
        out->cookies_written_len = cbuf.len;
    }

    engine_cleanup(&engine);
    return 0;
}

void rc_js_sandbox_result_free(RcJsRunResult *res) {
    if (!res) return;
    free(res->html);
    free(res->navigation_url);
    free(res->cookies_written);
    free(res->first_error);
    memset(res, 0, sizeof(*res));
}
