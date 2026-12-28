#include "dom_distill.h"
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include "name_scan.h"

typedef struct {
  const uint8_t *p;
  size_t n;
} Str;
#define LIT(s) ((Str){(const uint8_t *)(s), sizeof(s) - 1})
static Str span(const uint8_t *s, RcSpan x) { return (Str){s + x.off, x.len}; }
static Str slice(const uint8_t *s, size_t a, size_t b) {
  return (Str){s + a, b - a};
}
#include "vocabulary.h"
static inline bool space(uint8_t b) { return (CHAR_CLASS[b] & CC_SPACE) != 0; }
static inline bool alpha(uint8_t b) { return (CHAR_CLASS[b] & CC_ALPHA) != 0; }
static inline uint8_t lower(uint8_t b) { return alpha(b) ? (uint8_t)(b | 32) : b; }
static bool same(Str a, Str b) {
  return a.n == b.n && (!a.n || !memcmp(a.p, b.p, a.n));
}
static inline __attribute__((always_inline)) bool equal(Str a, Str b) {
  if (a.n != b.n)
    return false;
  for (size_t i = 0; i < a.n; i++)
    if (lower(a.p[i]) != lower(b.p[i]))
      return false;
  return true;
}
#define IS(a, b) equal(a, LIT(b))
static bool contains(Str a, Str b, bool ci) {
  if (!ci && b.n) {
    while (a.n >= b.n) {
      const uint8_t *at = memchr(a.p, b.p[0], a.n - b.n + 1);
      if (!at)
        return false;
      if (!memcmp(at, b.p, b.n))
        return true;
      a.n -= (size_t)(at - a.p) + 1;
      a.p = at + 1;
    }
    return false;
  }
  for (size_t i = 0; i + b.n <= a.n; i++) {
    Str part = {a.p + i, b.n};
    if (ci ? equal(part, b) : same(part, b))
      return true;
  }
  return false;
}
#define HAS(a, b) contains(a, LIT(b), true)
typedef struct {
  const uint8_t *html, *decoded;
  size_t split;
} Source;
static Str get(Source s, RcSpan x) {
  if (x.off < s.split)
    return span(s.html, x);
  return (Str){s.decoded + (x.off - s.split), x.len};
}
static Str attr(Source s, const RcAttr *attrs, const RcDomNode *n, Str key) {
  for (size_t j = 0; j < n->count; j++) {
    const RcAttr *a = &attrs[n->first + j];
    if (equal(get(s, a->key), key))
      return get(s, a->value);
  }
  return (Str){0};
}
#define ATTR(n, k) attr(s, attrs, n, LIT(k))

static inline uint64_t word_bits(Str w) {
  if (w.n > WORD_MAX || !((WORD_LEN_MASK >> w.n) & 1))
    return 0;
  uint32_t first = (uint32_t)(uint8_t)((w.p[0] | 32) - 'a');
  if (first >= 26 || !((WORD_FIRST_MASK >> first) & 1))
    return 0;
  uint64_t q0 = 0, q1 = ((uint64_t)w.n << 56);
#if !defined(__BYTE_ORDER__) || __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
  if (w.n >= 8) {
    memcpy(&q0, w.p, 8);
    q0 |= UINT64_C(0x2020202020202020);
    if (w.n > 8) {
      uint64_t tail;
      memcpy(&tail, w.p + w.n - 8, 8);
      tail >>= (16 - w.n) * 8;
      tail |= UINT64_C(0x2020202020202020) >> ((16 - w.n) * 8);
      q1 |= tail;
    }
  } else if (w.n >= 4) {
    uint32_t lo, hi;
    memcpy(&lo, w.p, 4);
    memcpy(&hi, w.p + w.n - 4, 4);
    q0 = ((uint64_t)lo | ((uint64_t)hi << ((w.n - 4) * 8))) |
         (UINT64_C(0x2020202020202020) >> ((8 - w.n) * 8));
  } else {
    uint16_t lo;
    memcpy(&lo, w.p, 2);
    q0 = ((uint64_t)lo | (w.n == 3 ? ((uint64_t)w.p[2] << 16) : 0)) |
         (UINT64_C(0x2020202020202020) >> ((8 - w.n) * 8));
  }
#else
  for (size_t i = 0; i < w.n && i < 8; i++)
    q0 |= (uint64_t)(w.p[i] | 32) << (i * 8);
  for (size_t i = 8; i < w.n; i++)
    q1 |= (uint64_t)(w.p[i] | 32) << ((i - 8) * 8);
#endif
  uint32_t slot = (uint32_t)(((q0 ^ (q1 * UINT64_C(0x9e3779b97f4a7c15))) *
                              UINT64_C(0xbf58476d1ce4e5b9)) >>
                             54);
  while (words[slot].w1) {
    if (words[slot].w0 == q0 && words[slot].w1 == q1)
      return words[slot].bits;
    slot = (slot + 1) & 1023;
  }
  return 0;
}

static inline bool is_qualifier_prefix(Str w) {
  switch (w.n) {
  case 2:
    return ((w.p[0] | 32) == 'n' && (w.p[1] | 32) == 'o') ||
           ((w.p[0] | 32) == 'j' && (w.p[1] | 32) == 's');
  case 3:
    return ((w.p[0] | 32) == 'h' && (w.p[1] | 32) == 'a' &&
            (w.p[2] | 32) == 's') ||
           ((w.p[0] | 32) == 'n' && (w.p[1] | 32) == 'o' &&
            (w.p[2] | 32) == 't');
  case 4:
    return (((w.p[0] | 32) == 'w' && (w.p[1] | 32) == 'i' &&
             (w.p[2] | 32) == 't' && (w.p[3] | 32) == 'h') ||
            ((w.p[0] | 32) == 'h' && (w.p[1] | 32) == 'i' &&
             (w.p[2] | 32) == 'd' && (w.p[3] | 32) == 'e'));
  case 7:
    return (w.p[0] | 32) == 'w' && IS(w, "without");
  default:
    return false;
  }
}

static inline bool is_body_word(Str w) {
  if (w.n == 4) {
    uint8_t c0 = w.p[0] | 32;
    return (c0 == 'b' && IS(w, "body")) || (c0 == 't' && IS(w, "text"));
  }
  return w.n == 7 && (w.p[0] | 32) == 'c' && IS(w, "content");
}

static inline bool is_kind_word(Str w) {
  switch (w.n) {
  case 4:
    return (w.p[0] | 32) == 'p' && IS(w, "post");
  case 5:
    return ((w.p[0] | 32) == 'e' && IS(w, "entry")) ||
           ((w.p[0] | 32) == 's' && IS(w, "story"));
  case 7:
    return (w.p[0] | 32) == 'a' && IS(w, "article");
  default:
    return false;
  }
}

static uint64_t read_value(Str value) {
  uint64_t bits = 0;
  bool kind = false;
  const uint64_t letters = V_NAMES_FORUM | V_NAMES_THREAD | V_POST |
                           V_POST_PART | V_PRODUCT | V_PRODUCT_PART | V_MANUAL;
  for (size_t i = 0; i < value.n;) {
    uint8_t cls = CHAR_CLASS[value.p[i]];
    if (cls & CC_SPACE) {
      i++;
      continue;
    }
    size_t start = i++;
    uint8_t cls_or = cls;
    while (i < value.n) {
      uint8_t c = CHAR_CLASS[value.p[i]];
      if (c & CC_SPACE)
        break;
      cls_or |= c;
      i++;
    }
    if (!(cls_or & CC_ALPHA)) {
      if (cls_or & CC_DIGIT)
        kind = false;
      continue;
    }
    Str v = slice(value.p, start, i);
    if (!(bits & V_UNSEEN) && v.n <= 20 && ((UNSEEN_LEN_MASK >> v.n) & 1) &&
        unseen(v))
      bits |= V_UNSEEN;
    if (!(bits & V_CART) && v.n >= CART_MIN && (cls_or & CC_CART)) {
      for (size_t j = 0; j + CART_MIN <= v.n; j++) {
        if ((CHAR_CLASS[v.p[j]] & CC_CART) &&
            cart((Str){v.p + j, v.n - j})) {
          bits |= V_CART;
          break;
        }
      }
    }
    bool qualified = false;
    for (size_t j = 0; j < v.n;) {
      uint8_t c_cls = CHAR_CLASS[v.p[j]];
      if (!(c_cls & CC_ALNUM)) {
        j++;
        continue;
      }
      size_t a = j++;
      bool digits = (c_cls & CC_DIGIT) != 0;
      uint8_t prev_lower = c_cls & CC_LOWER;
      while (j < v.n) {
        uint8_t nc = CHAR_CLASS[v.p[j]];
        if (!(nc & CC_ALNUM) || (prev_lower && (nc & CC_UPPER)))
          break;
        digits |= (nc & CC_DIGIT) != 0;
        prev_lower = nc & CC_LOWER;
        j++;
      }
      Str w = slice(v.p, a, j);
      if (!a && j < v.n && v.p[j] == '-' && is_qualifier_prefix(w))
        qualified = true;
      uint64_t mask = digits ? 0 : word_bits(w);
      if (__builtin_expect(digits, 0)) {
        for (size_t l = a; l < j;) {
          if (!(CHAR_CLASS[v.p[l]] & CC_ALPHA)) {
            l++;
            continue;
          }
          size_t begin = l++;
          while (l < j && (CHAR_CLASS[v.p[l]] & CC_ALPHA))
            l++;
          bits |= word_bits(slice(v.p, begin, l)) & letters;
        }
      }
      bits |= mask & letters;
      if (qualified)
        continue;
      bits |= mask;
      if (__builtin_expect(kind, 0) && !digits && is_body_word(w))
        bits |= V_TEXT_BODY;
      kind = !digits && is_kind_word(w);
    }
  }
  return bits;
}

typedef struct {
  uint64_t bits;
  uint8_t key[32];
  uint8_t len;
} SmallVocabEntry;

typedef struct {
  const uint8_t *name;
  uint32_t len, gen;
  uint64_t bits;
} NameEntry;

static _Thread_local SmallVocabEntry small_cache[2048];
static _Thread_local NameEntry cache[2048];
static _Thread_local uint32_t generation;

static inline uint64_t fast_name_hash(const uint8_t *p, size_t n) {
  uint64_t h = 0x9e3779b97f4a7c15ULL ^ (uint64_t)n * 0xbf58476d1ce4e5b9ULL;
  size_t i = 0;
  for (; i + 8 <= n; i += 8) {
    uint64_t v;
    memcpy(&v, p + i, 8);
    h = (h ^ v) * 0x94d049bb133111ebULL;
    h ^= h >> 31;
  }
  if (i + 4 <= n) {
    uint32_t v;
    memcpy(&v, p + i, 4);
    h = (h ^ v) * 0x94d049bb133111ebULL;
    i += 4;
  }
  for (; i < n; i++)
    h = (h ^ p[i]) * 0x100000001b3ULL;
  return h ^ (h >> 29);
}

static uint64_t vocabulary(Str value) {
  if (!value.n)
    return 0;
  uint64_t h = fast_name_hash(value.p, value.n);
  if (__builtin_expect(value.n <= 32, 1)) {
    SmallVocabEntry *e = &small_cache[h & 2047];
    if (e->len == value.n && !memcmp(e->key, value.p, value.n))
      return e->bits;
    uint64_t bits = read_value(value);
    memcpy(e->key, value.p, value.n);
    e->len = (uint8_t)value.n;
    e->bits = bits;
    return bits;
  }
  NameEntry *e = &cache[h & 2047];
  if (e->gen == generation && e->len == value.n &&
      !memcmp(e->name, value.p, value.n))
    return e->bits;
  e->name = value.p;
  e->len = (uint32_t)value.n;
  e->gen = generation;
  return e->bits = read_value(value);
}

#define RC_MAX_DOM_DEPTH 512u
#define TL_MAX_NODES 4096u
#define TL_MAX_ATTRS 8192u
#define TL_MAX_SELECT 4096u
#define TL_MAX_DISTILL 4096u

static _Thread_local RcDomNode *tl_nodes;
static _Thread_local size_t tl_ncap;
static _Thread_local bool tl_nodes_in_use;

static _Thread_local RcAttr *tl_attrs;
static _Thread_local size_t tl_acap;
static _Thread_local bool tl_attrs_in_use;

static _Thread_local uint8_t *tl_sel_scratch;
static _Thread_local size_t tl_sel_cap;
static _Thread_local bool tl_sel_in_use;

static void *grow(void *p, size_t *cap, size_t width) {
  size_t n = *cap ? (*cap <= SIZE_MAX / 2 ? *cap * 2 : 0) : 128;
  if (!n || n > SIZE_MAX / width)
    return NULL;
  void *q = realloc(p, n * width);
  if (q)
    *cap = n;
  return q;
}

static bool reserve_nodes(RcArena *d) {
  if (d->len < d->cap)
    return true;
  if (d->nodes == tl_nodes) {
    if (d->cap < TL_MAX_NODES) {
      size_t ncap = d->cap * 2;
      if (ncap > TL_MAX_NODES)
        ncap = TL_MAX_NODES;
      RcDomNode *q = realloc(tl_nodes, ncap * sizeof(RcDomNode));
      if (!q)
        return false;
      tl_nodes = q;
      tl_ncap = ncap;
      d->nodes = q;
      d->cap = ncap;
      return true;
    }
    // Spill to heap once node count exceeds the thread-local cap.
    size_t ncap = d->cap <= SIZE_MAX / 2 ? d->cap * 2 : 0;
    if (!ncap || ncap > SIZE_MAX / sizeof(RcDomNode))
      return false;
    RcDomNode *q = malloc(ncap * sizeof(RcDomNode));
    if (!q)
      return false;
    memcpy(q, d->nodes, d->len * sizeof(RcDomNode));
    tl_nodes_in_use = false;
    d->nodes = q;
    d->cap = ncap;
    return true;
  }
  void *q = grow(d->nodes, &d->cap, sizeof(RcDomNode));
  if (!q)
    return false;
  d->nodes = q;
  return true;
}

static bool reserve_attrs(RcArena *d) {
  if (d->nattrs < d->acap)
    return true;
  if (d->attrs == tl_attrs) {
    if (d->acap < TL_MAX_ATTRS) {
      size_t ncap = d->acap * 2;
      if (ncap > TL_MAX_ATTRS)
        ncap = TL_MAX_ATTRS;
      RcAttr *q = realloc(tl_attrs, ncap * sizeof(RcAttr));
      if (!q)
        return false;
      tl_attrs = q;
      tl_acap = ncap;
      d->attrs = q;
      d->acap = ncap;
      return true;
    }
    // Spill to heap once attribute count exceeds the thread-local cap.
    size_t ncap = d->acap <= SIZE_MAX / 2 ? d->acap * 2 : 0;
    if (!ncap || ncap > SIZE_MAX / sizeof(RcAttr))
      return false;
    RcAttr *q = malloc(ncap * sizeof(RcAttr));
    if (!q)
      return false;
    memcpy(q, d->attrs, d->nattrs * sizeof(RcAttr));
    tl_attrs_in_use = false;
    d->attrs = q;
    d->acap = ncap;
    return true;
  }
  void *q = grow(d->attrs, &d->acap, sizeof(RcAttr));
  if (!q)
    return false;
  d->attrs = q;
  return true;
}

#define RESERVE_NODES(d)                                                       \
  do {                                                                         \
    if ((d)->len == (d)->cap && !reserve_nodes(d))                             \
      goto fail;                                                               \
  } while (0)
#define RESERVE_ATTRS(d)                                                       \
  do {                                                                         \
    if ((d)->nattrs == (d)->acap && !reserve_attrs(d))                         \
      goto fail;                                                               \
  } while (0)

void rc_dom_free(RcArena *d) {
  if (d->nodes) {
    if (d->nodes == tl_nodes)
      tl_nodes_in_use = false;
    else
      free(d->nodes);
  }
  if (d->attrs) {
    if (d->attrs == tl_attrs)
      tl_attrs_in_use = false;
    else
      free(d->attrs);
  }
  *d = (RcArena){0};
}

static size_t find_end(const uint8_t *s, size_t i, size_t len, Str term) {
  while (i + term.n <= len) {
    size_t rel = inline_find_byte(s + i, len - i - term.n + 1, *term.p);
    if (rel >= len - i - term.n + 1)
      break;
    i += rel;
    if (!memcmp(s + i, term.p, term.n))
      return i;
    i++;
  }
  return len;
}

static size_t raw_end(const uint8_t *s, size_t i, size_t len, Str tag,
                      bool is_svg, size_t *after) {
  if (!is_svg) {
    // Non-SVG raw elements cannot nest, so scan directly for </tag.
    uint64_t want = 0, ci_mask = 0;
    if (tag.n >= 4 && tag.n <= 8) {
      for (size_t k = 0; k < tag.n; k++)
        want |= (uint64_t)lower(tag.p[k]) << (k * 8);
      ci_mask = UINT64_C(0x2020202020202020) >> ((8 - tag.n) * 8);
    }
    while (i < len) {
      size_t rel = inline_find_byte(s + i, len - i, '<');
      if (rel >= len - i)
        break;
      size_t a = i + rel;
      i = a + 1;
      if (i + 1 + tag.n >= len || s[i] != '/')
        continue;
      i++;
      if (tag.n >= 4 && tag.n <= 8) {
#if !defined(__BYTE_ORDER__) || __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
        uint64_t got;
        if (tag.n == 8) {
          memcpy(&got, s + i, 8);
        } else {
          uint32_t lo, hi;
          memcpy(&lo, s + i, 4);
          memcpy(&hi, s + i + tag.n - 4, 4);
          got = (uint64_t)lo | ((uint64_t)hi << ((tag.n - 4) * 8));
        }
        if ((got | ci_mask) != want)
          continue;
#else
        if (!equal(slice(s, i, i + tag.n), tag))
          continue;
#endif
      } else if (!equal(slice(s, i, i + tag.n), tag)) {
        continue;
      }
      i += tag.n;
      uint8_t c = s[i];
      if (!space(c) && c != '>' && c != '/')
        continue;
      if (c != '>')
        i += inline_find_byte(s + i, len - i, '>');
      *after = i < len ? i + 1 : len;
      return a;
    }
    *after = len;
    return len;
  }
  size_t depth = 1;
  while (i < len) {
    size_t rel = inline_find_byte(s + i, len - i, '<');
    if (rel >= len - i)
      break;
    size_t a = i + rel;
    i = a + 1;
    bool close = i < len && s[i] == '/';
    if (close)
      i++;
    if (i + 3 >= len || (s[i] | 32) != 's' || (s[i + 1] | 32) != 'v' ||
        (s[i + 2] | 32) != 'g')
      continue;
    i += 3;
    uint8_t c = s[i];
    if (!space(c) && c != '>' && c != '/')
      continue;
    if (c != '>')
      i += inline_find_byte(s + i, len - i, '>');
    if (close && --depth == 0) {
      *after = i < len ? i + 1 : len;
      return a;
    }
    if (!close && s[i - 1] != '/')
      depth++;
  }
  *after = len;
  return len;
}

static inline size_t skip_space(const uint8_t *s, size_t i, size_t len) {
  if (i == len || !space(s[i]))
    return i;
  i++;
#ifdef __AVX2__
  if (i < len && space(s[i])) {
    const __m128i lo =
        _mm_setr_epi8(2, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 0, 0);
    const __m128i hi =
        _mm_setr_epi8(1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    while (len - i >= 16) {
      uint32_t stop = ~class_mask16(s + i, lo, hi) & 0xffff;
      if (stop)
        return i + __builtin_ctz(stop);
      i += 16;
    }
  }
#endif
  while (i < len && space(s[i]))
    i++;
  return i;
}

typedef struct {
  uint32_t index, paragraph;
} Frame;
int rc_dom_parse(const uint8_t *s, size_t len, RcArena *d) {
  *d = (RcArena){0};
  if (len >= UINT32_MAX)
    return -1;
  // Borrow names only for this parse, including long utility-class lists.
  if (++generation == 0) {
    memset(cache, 0, sizeof(cache));
    generation = 1;
  }
  Frame stack[RC_MAX_DOM_DEPTH];
  size_t depth = 0, para = 0;
  uint32_t open_counts[128] = {0};
  uint32_t open_custom = 0;
  bool cdata_exhausted = false;
  size_t init_ncap = len / 28;
  if (init_ncap < 64)
    init_ncap = 64;
  if (init_ncap > TL_MAX_NODES)
    init_ncap = TL_MAX_NODES;
  if (!tl_nodes_in_use) {
    if (init_ncap > tl_ncap) {
      size_t want = tl_ncap ? tl_ncap : 64;
      while (want < init_ncap && want < TL_MAX_NODES)
        want *= 2;
      if (want > TL_MAX_NODES)
        want = TL_MAX_NODES;
      RcDomNode *q = realloc(tl_nodes, want * sizeof(RcDomNode));
      if (!q)
        goto fail;
      tl_nodes = q;
      tl_ncap = want;
    }
    d->nodes = tl_nodes;
    d->cap = tl_ncap;
    tl_nodes_in_use = true;
  } else {
    d->nodes = malloc(init_ncap * sizeof(RcDomNode));
    if (!d->nodes)
      goto fail;
    d->cap = init_ncap;
  }
  size_t init_acap = len / 32;
  if (init_acap < 64)
    init_acap = 64;
  if (init_acap > TL_MAX_ATTRS)
    init_acap = TL_MAX_ATTRS;
  if (!tl_attrs_in_use) {
    if (init_acap > tl_acap) {
      size_t want = tl_acap ? tl_acap : 64;
      while (want < init_acap && want < TL_MAX_ATTRS)
        want *= 2;
      if (want > TL_MAX_ATTRS)
        want = TL_MAX_ATTRS;
      RcAttr *q = realloc(tl_attrs, want * sizeof(RcAttr));
      if (!q)
        goto fail;
      tl_attrs = q;
      tl_acap = want;
    }
    d->attrs = tl_attrs;
    d->acap = tl_acap;
    tl_attrs_in_use = true;
  } else {
    d->attrs = malloc(init_acap * sizeof(RcAttr));
    if (!d->attrs)
      goto fail;
    d->acap = init_acap;
  }
  // Mark nodes[0].traits = 1 so tree() knows normalize/template hints are populated.
  d->nodes[d->len++] = (RcDomNode){.traits = 1};
#define POP()                                                                  \
  do {                                                                         \
    Frame f = stack[--depth];                                                  \
    uint8_t pop_id = d->nodes[f.index].tag_id;                                 \
    if (pop_id)                                                                \
      open_counts[pop_id]--;                                                   \
    else                                                                       \
      open_custom--;                                                           \
    d->nodes[f.index].end = d->len;                                            \
    para = f.paragraph;                                                        \
  } while (0)
#define PARENT (depth ? stack[depth - 1].index : 0)
  enum { OTHER, ITEM, TERM, ROW, CELL, OPTION, BODY };
  enum {
    TP_GROUP_MASK = 7,
    TP_CLOSES_P = 1 << 3,
    TP_VOID = 1 << 4,
    TP_SELF_RAW = 1 << 5,
    TP_RAW = 1 << 6,
    TP_RESET_PARA = 1 << 7,
  };
  static const uint16_t tag_props[256] = {
      [TAG_ADDRESS] = TP_CLOSES_P,
      [TAG_AREA] = TP_VOID,
      [TAG_ARTICLE] = TP_CLOSES_P,
      [TAG_ASIDE] = TP_CLOSES_P,
      [TAG_BASE] = TP_VOID,
      [TAG_BLOCKQUOTE] = TP_CLOSES_P,
      [TAG_BODY] = BODY,
      [TAG_BR] = TP_VOID,
      [TAG_COL] = TP_VOID,
      [TAG_DD] = TERM | TP_CLOSES_P,
      [TAG_DETAILS] = TP_CLOSES_P,
      [TAG_DIV] = TP_CLOSES_P,
      [TAG_DL] = TP_CLOSES_P,
      [TAG_DT] = TERM | TP_CLOSES_P,
      [TAG_EMBED] = TP_VOID,
      [TAG_FIELDSET] = TP_CLOSES_P,
      [TAG_FIGCAPTION] = TP_CLOSES_P,
      [TAG_FIGURE] = TP_CLOSES_P,
      [TAG_FOOTER] = TP_CLOSES_P,
      [TAG_FORM] = TP_CLOSES_P,
      [TAG_H1] = TP_CLOSES_P,
      [TAG_H2] = TP_CLOSES_P,
      [TAG_H3] = TP_CLOSES_P,
      [TAG_H4] = TP_CLOSES_P,
      [TAG_H5] = TP_CLOSES_P,
      [TAG_H6] = TP_CLOSES_P,
      [TAG_HEADER] = TP_CLOSES_P,
      [TAG_HR] = TP_VOID | TP_CLOSES_P,
      [TAG_IFRAME] = TP_SELF_RAW | TP_RAW,
      [TAG_IMG] = TP_VOID,
      [TAG_INPUT] = TP_VOID,
      [TAG_KEYGEN] = TP_VOID,
      [TAG_LI] = ITEM | TP_CLOSES_P,
      [TAG_LINK] = TP_VOID,
      [TAG_MAIN] = TP_CLOSES_P,
      [TAG_MATH] = TP_SELF_RAW,
      [TAG_MENU] = TP_CLOSES_P,
      [TAG_META] = TP_VOID,
      [TAG_NAV] = TP_CLOSES_P,
      [TAG_OL] = TP_CLOSES_P,
      [TAG_OPTION] = OPTION,
      [TAG_P] = TP_CLOSES_P,
      [TAG_PARAM] = TP_VOID,
      [TAG_PRE] = TP_CLOSES_P,
      [TAG_SCRIPT] = TP_RAW,
      [TAG_SEARCH] = TP_CLOSES_P,
      [TAG_SECTION] = TP_CLOSES_P,
      [TAG_SOURCE] = TP_VOID,
      [TAG_STYLE] = TP_RAW,
      [TAG_SVG] = TP_SELF_RAW | TP_RAW,
      [TAG_TABLE] = TP_CLOSES_P | TP_RESET_PARA,
      [TAG_TD] = CELL | TP_RESET_PARA,
      [TAG_TEMPLATE] = TP_SELF_RAW,
      [TAG_TEXTAREA] = TP_RAW,
      [TAG_TH] = CELL | TP_RESET_PARA,
      [TAG_TITLE] = TP_RAW,
      [TAG_TR] = ROW,
      [TAG_TRACK] = TP_VOID,
      [TAG_UL] = TP_CLOSES_P,
      [TAG_WBR] = TP_VOID,
  };
  for (size_t i = 0; i < len;) {
    size_t a = i;
    RESERVE_NODES(d);
    if (s[i] != '<') {
      uint32_t text_traits = 0;
      i += inline_find_text_break(s + i, len - i);
      if (i < len && s[i] != '<') {
        text_traits = 1;
        i++;
        i += inline_find_byte(s + i, len - i, '<');
      }
      d->nodes[d->len] = (RcDomNode){.data = {a, i - a},
                                     .parent = PARENT,
                                     .kind = 1,
                                     .traits = text_traits,
                                     .end = d->len + 1};
      d->len++;
      continue;
    }
    bool closing = i + 1 < len && s[i + 1] == '/';
    size_t start = i + 1 + closing;
    if (start >= len || !alpha(s[start])) {
      uint8_t kind = 1;
      uint32_t text_traits = 0;
      size_t end;
      if (len - i >= 4 && !memcmp(s + i, "<!--", 4)) {
        a += 4;
        end = find_end(s, a, len, LIT("-->"));
        i = end < len ? end + 3 : len;
        if (!((end - a == 1 && s[a] == '$') ||
              (end - a == 2 &&
               ((s[a] == '/' && s[a + 1] == '$') || s[a] == '$'))))
          continue;
        kind = 3;
      } else if (len - i >= 9 && !memcmp(s + i, "<![CDATA[", 9)) {
        a += 9;
        end = cdata_exhausted ? len : find_end(s, a, len, LIT("]]>"));
        if (end == len) {
          cdata_exhausted = true;
          i = a;
          continue;
        }
        i = end + 3;
        kind = 2;
      } else if (i + 1 < len && (s[i + 1] == '!' || s[i + 1] == '?')) {
        i = find_end(s, i, len, LIT(">"));
        if (i < len)
          i++;
        continue;
      } else {
        i++;
        i += inline_find_text_break(s + i, len - i);
        if (i < len && s[i] != '<') {
          text_traits = 1;
          i++;
          i += inline_find_byte(s + i, len - i, '<');
        }
        end = i;
      }
      d->nodes[d->len] = (RcDomNode){.data = {a, end - a},
                                     .parent = PARENT,
                                     .kind = kind,
                                     .traits = text_traits,
                                     .end = d->len + 1};
      d->len++;
      continue;
    }
    i = skip_name(s, len, start);
    Str tag = slice(s, start, i);
    if (closing) {
      uint8_t id = tag_id(tag);
      if (i < len && s[i] != '>')
        i += inline_find_byte(s + i, len - i, '>');
      if (i < len)
        i++;
      if (id ? open_counts[id] == 0 : open_custom == 0)
        continue;
      size_t j = depth;
      while (j) {
        const RcDomNode *open = &d->nodes[stack[j - 1].index];
        if (open->tag_id == id && (id || equal(span(s, open->data), tag)))
          break;
        j--;
      }
      if (j) {
        uint32_t first = stack[j - 1].index;
        d->nodes[first].rank = a;
        while (depth >= j)
          POP();
        size_t count = d->len - first;
        if (count < 8 || d->nodes[first].parent != PARENT)
          continue;
        // Only byte-identical, balanced siblings can share source spans and
        // attributes.
        size_t from = d->nodes[first].data.off - 1;
        size_t width = i - from;
        while (width <= len - i) {
          size_t next = skip_space(s, i, len);
          if (width > len - next || memcmp(s + from, s + next, width))
            break;
          if (next > i) {
            RESERVE_NODES(d);
            d->nodes[d->len] = (RcDomNode){.data = {i, next - i},
                                           .parent = PARENT,
                                           .kind = 1,
                                           .end = d->len + 1};
            d->len++;
          }
          uint32_t delta = d->len - first;
          for (uint32_t k = 0; k < count; k++) {
            RESERVE_NODES(d);
            RcDomNode copy = d->nodes[first + k];
            copy.prev = first + k;
            copy.end += delta;
            if (k)
              copy.parent += delta;
            d->nodes[d->len++] = copy;
          }
          i = next + width;
        }
      }
      continue;
    }
    uint32_t tag_traits;
    uint8_t id = tag_id_with_traits(tag, &tag_traits);
    uint16_t tp = tag_props[id];
    if (para && (tp & TP_CLOSES_P)) {
      size_t target = para;
      while (depth >= target)
        POP();
    }
    uint8_t implicit = tp & TP_GROUP_MASK;
    if (implicit != OTHER) {
      bool has_open = false;
      switch (implicit) {
      case ITEM:
        has_open = open_counts[TAG_LI] != 0;
        break;
      case TERM:
        has_open = (open_counts[TAG_DT] | open_counts[TAG_DD]) != 0;
        break;
      case ROW:
        has_open = open_counts[TAG_TR] != 0;
        break;
      case CELL:
        has_open = (open_counts[TAG_TD] | open_counts[TAG_TH]) != 0;
        break;
      case OPTION:
        has_open = open_counts[TAG_OPTION] != 0;
        break;
      default:
        has_open = open_counts[TAG_HEAD] != 0;
        break;
      }
      if (has_open)
        for (size_t j = depth; j; j--) {
          uint8_t v = d->nodes[stack[j - 1].index].tag_id;
          bool stop, found;
          switch (implicit) {
          case ITEM:
            stop = v == TAG_UL || v == TAG_OL || v == TAG_MENU;
            found = v == TAG_LI;
            break;
          case TERM:
            stop = v == TAG_DL;
            found = v == TAG_DT || v == TAG_DD;
            break;
          case ROW:
            stop = v == TAG_TABLE;
            found = v == TAG_TR;
            break;
          case CELL:
            stop = v == TAG_TR || v == TAG_TABLE;
            found = v == TAG_TD || v == TAG_TH;
            break;
          case OPTION:
            stop = v == TAG_SELECT || v == TAG_DATALIST;
            found = v == TAG_OPTION;
            break;
          default:
            stop = v == TAG_HTML;
            found = v == TAG_HEAD;
          }
          if (stop)
            break;
          if (found) {
            while (depth >= j)
              POP();
            break;
          }
        }
    }
    RcDomNode n = {.tag_id = id,
                   .parent = PARENT,
                   .data = {start, tag.n},
                   .first = d->nattrs,
                   .traits = tag_traits,
                   .end = d->len + 1};
    bool self = false;
    while (i < len && s[i] != '>') {
      if (space(s[i])) {
        i = skip_space(s, i, len);
        if (i >= len || s[i] == '>')
          break;
      }
      if (s[i] == '/' || s[i] == '=') {
        self = s[i] == '/' && i + 1 < len && s[i + 1] == '>';
        i++;
        continue;
      }
      size_t k = i;
      i = scan_attr_name(true, s, len, i);
      RcSpan key = {k, i - k};
      i = skip_space(s, i, len);
      size_t v = i, end = i;
      if (i < len && s[i] == '=') {
        i = skip_space(s, i + 1, len);
        uint8_t quote = i < len && (s[i] == '"' || s[i] == 39) ? s[i++] : 0;
        v = i;
        if (quote) {
          i += inline_find_quote_or_amp(s + i, len - i, quote, &n.traits);
        } else {
          while (i < len && !space(s[i]) && s[i] != '>') {
            if (s[i] == '&' || s[i] == 0)
              n.traits |= 2;
            i++;
          }
        }
        end = i;
        if (quote && i < len)
          i++;
      }
      RESERVE_ATTRS(d);
      d->attrs[d->nattrs++] = (RcAttr){key, {v, end - v}};
      n.count++;
      if (key.len == 2) {
#if !defined(__BYTE_ORDER__) || __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
        uint16_t k2;
        memcpy(&k2, s + key.off, 2);
        if ((k2 | 0x2020u) == 0x6469u) {
#else
        if ((s[key.off] | 32) == 'i' && (s[key.off + 1] | 32) == 'd') {
#endif
          size_t vlen = end - v;
          if (id == TAG_TEMPLATE) {
            n.traits |= 16;
            if (vlen >= 2 && (s[v] == 'B' || s[v] == 'P') && s[v + 1] == ':')
              n.traits |= 8;
          }
          n.bits |= vocabulary(slice(s, v, end));
        }
      } else if (key.len == 5) {
#if !defined(__BYTE_ORDER__) || __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
        uint32_t k4;
        memcpy(&k4, s + key.off, 4);
        if ((k4 | 0x20202020u) == 0x73616c63u &&
            (s[key.off + 4] | 32) == 's') {
#else
        if ((s[key.off] | 32) == 'c' && (s[key.off + 1] | 32) == 'l' &&
            (s[key.off + 2] | 32) == 'a' && (s[key.off + 3] | 32) == 's' &&
            (s[key.off + 4] | 32) == 's') {
#endif
          n.bits |= vocabulary(slice(s, v, end));
        }
      }
    }
    if (i < len)
      i++;
    uint32_t idx = d->len;
    d->nodes[d->len++] = n;
    if ((tp & TP_VOID) || (self && (tp & TP_SELF_RAW)))
      continue;
    if (tp & TP_RAW) {
      // A missing SVG close must not consume the parent and following content.
      if (id == TAG_SVG && n.parent && i + 2 < len && s[i] == '<' &&
          s[i + 1] == '/') {
        Str parent = span(s, d->nodes[n.parent].data);
        if (parent.n < len - i - 2 &&
            equal(slice(s, i + 2, i + 2 + parent.n), parent) &&
            (space(s[i + 2 + parent.n]) || s[i + 2 + parent.n] == '>'))
          continue;
      }
      size_t after;
      size_t end = raw_end(s, i, len, tag, id == TAG_SVG, &after);
      Str type = attr((Source){s, s + len, len}, d->attrs, &n, LIT("type"));
      if (end > i && id != TAG_SVG &&
          (end - i <= 256 || IS(type, "application/ld+json") ||
           HAS(type, "math/tex") || (id == TAG_TITLE || id == TAG_TEXTAREA))) {
        RESERVE_NODES(d);
        uint8_t child_kind =
            (id == TAG_TITLE || id == TAG_TEXTAREA) ? 1 : 2;
        uint32_t child_traits =
            (child_kind == 1 &&
             inline_find_text_break(s + i, end - i) < end - i)
                ? 1
                : 0;
        d->nodes[d->len] = (RcDomNode){.data = {i, end - i},
                                       .parent = idx,
                                       .kind = child_kind,
                                       .traits = child_traits,
                                       .end = d->len + 1};
        d->len++;
        d->nodes[idx].end = d->len;
      }
      if (id == TAG_SCRIPT)
        d->nodes[idx].rank = end - i;
      i = after;
      continue;
    }
    if (depth < RC_MAX_DOM_DEPTH) {
      stack[depth++] = (Frame){idx, para};
      if (id)
        open_counts[id]++;
      else
        open_custom++;
      if (id == TAG_P)
        para = depth;
      if (tp & TP_RESET_PARA)
        para = 0;
    }
  }
  while (depth)
    POP();
  d->nodes[0].end = d->len;
  return 0;
fail:
  rc_dom_free(d);
  return -1;
#undef RESERVE_NODES
#undef RESERVE_ATTRS
#undef PARENT
#undef POP
}

static bool matches(Source s, const RcDomNode *n, const RcAttr *attrs,
                    const uint8_t *q, const RcTest *t) {
  Str key = span(q, t->key), v = span(q, t->value);
  switch (t->op) {
  case '*':
    return true;
  case 't':
    return equal(get(s, n->data), key);
  case 'l':
    return n->last;
  case 'n': {
    int64_t diff = (int64_t)n->rank - t->b;
    return t->a ? diff % t->a == 0 && diff / t->a >= 0 : diff == 0;
  }
  default:
    break;
  }
  Str a = t->op == '#'   ? ATTR(n, "id")
          : t->op == '.' ? ATTR(n, "class")
                         : attr(s, attrs, n, key);
  if (!a.p)
    return false;
  switch (t->op) {
  case '?':
    return true;
  case '#':
  case '=':
    return same(a, v);
  case '^':
    return v.n && a.n >= v.n && !memcmp(a.p, v.p, v.n);
  case '$':
    return v.n && a.n >= v.n && !memcmp(a.p + a.n - v.n, v.p, v.n);
  case '%':
    return v.n && contains(a, v, false);
  case '.':
  case '~':
    for (size_t i = 0; i < a.n;) {
      if (space(a.p[i])) {
        i++;
        continue;
      }
      size_t start = i;
      while (i < a.n && !space(a.p[i]))
        i++;
      if (same(slice(a.p, start, i), v))
        return true;
    }
  }
  return false;
}

int rc_dom_select(const uint8_t *html, const uint8_t *decoded, size_t split,
                  RcDomNode *nodes, size_t len, const RcAttr *attrs,
                  const uint8_t *q, const RcTest *tests, size_t count) {
  if (!len || len > SIZE_MAX / 3)
    return -1;
  Source s = {html, decoded, split};
  bool heap_tmp = tl_sel_in_use || len > TL_MAX_SELECT;
  uint8_t *scratch = NULL;
  if (heap_tmp) {
    scratch = calloc(len, 3);
    if (!scratch)
      return -1;
  } else {
    tl_sel_in_use = true;
    size_t need = len * 3;
    if (need > tl_sel_cap) {
      size_t ncap = tl_sel_cap ? tl_sel_cap : 1024 * 3;
      while (ncap < need)
        ncap *= 2;
      if (ncap > TL_MAX_SELECT * 3)
        ncap = TL_MAX_SELECT * 3;
      uint8_t *p = realloc(tl_sel_scratch, ncap);
      if (!p) {
        tl_sel_in_use = false;
        return -1;
      }
      tl_sel_scratch = p;
      tl_sel_cap = ncap;
    }
    scratch = tl_sel_scratch;
    memset(scratch, 0, need);
  }
  int result = 0;
  uint8_t *prev = scratch, *now = scratch + len, *reach = now + len;
  for (size_t start = 0; start < count;) {
    size_t end = start + 1;
    while (end < count && !tests[end].join)
      end++;
    uint8_t join = tests[start].join;
    for (size_t i = 1; i < len; i++) {
      RcDomNode *n = &nodes[i];
      if (n->kind)
        continue;
      uint32_t base = join == '~' || join == '+' ? n->prev : n->parent;
      if (base >= i) {
        result = -1;
        goto cleanup;
      }
      reach[i] = join == ',' || prev[base] ||
                 ((join == ' ' || join == '~') && reach[base]);
      bool ok = reach[i], neg = false, group = true;
      for (size_t j = start; j < end && ok; j++) {
        if (tests[j].neg & 1) {
          neg = true;
          group = true;
        }
        bool yes = matches(s, n, attrs, q, &tests[j]);
        if (neg)
          group &= yes;
        else
          ok = yes;
        if (tests[j].neg & 2) {
          ok = !group;
          neg = false;
        }
      }
      now[i] = ok;
      if (end == count || tests[end].join == ',')
        n->selected |= ok;
    }
    uint8_t *tmp = now;
    now = prev;
    prev = tmp;
    start = end;
  }
cleanup:
  if (heap_tmp)
    free(scratch);
  else
    tl_sel_in_use = false;
  return result;
}

static int classify(const RcSignals *s) {
  int path = s->path;
  uint32_t h = s->hints;
  bool sells = s->prices >= 5 || s->products >= 12 || s->carts >= 3;
  if ((h & 1) || path == RC_PAGE_FORUM || s->forum >= 2 ||
      (s->forum && s->posts >= 3 && path != RC_PAGE_ARTICLE))
    return RC_PAGE_FORUM;
  if (path == RC_PAGE_DOCUMENTATION || s->manual >= 100)
    return RC_PAGE_DOCUMENTATION;
  if ((h & 2) || (h & 4 && h & 8))
    return RC_PAGE_COLLECTION;
  if (path == RC_PAGE_PRODUCT ||
      (h & 16 && !(path == RC_PAGE_COLLECTION && sells)))
    return RC_PAGE_PRODUCT;
  if (path == RC_PAGE_COLLECTION && (sells || (h & (8 | 32))))
    return RC_PAGE_COLLECTION;
  if (path == RC_PAGE_ARTICLE)
    return RC_PAGE_ARTICLE;
  if (h & 64 && !(h & 128) && path != -2 && path != RC_PAGE_LISTING)
    return s->products >= 30 && s->carts != 1 ? RC_PAGE_COLLECTION
                                              : RC_PAGE_PRODUCT;
  if (path == RC_PAGE_LISTING)
    return RC_PAGE_LISTING;
  if (path != -2 && (h & 128))
    return RC_PAGE_ARTICLE;
  if (path == -1 && s->code >= 4)
    return RC_PAGE_DOCUMENTATION;
  if (s->prices >= 10 && s->products >= 5)
    return RC_PAGE_COLLECTION;
  if (path == -1 && s->paragraphs * 5 >= (s->own + 1) * 4)
    return RC_PAGE_ARTICLE;
  if ((s->linked >= (s->own + 1) * 2 && s->paragraphs < 1500) ||
      (path == -2 && s->articles >= 8))
    return RC_PAGE_LISTING;
  return RC_PAGE_SERVICE;
}

enum {
  SF_CONTENT = 1 << 0,
  SF_FOREIGN = 1 << 1,
  SF_CONCEALED = 1 << 2,
  SF_PANEL = 1 << 3,
  SF_MODAL = 1 << 4,
  SF_WINDOW = 1 << 5,
};
typedef struct {
  uint64_t text, link, prose, own, paragraphs;
  uint32_t links, has, prices;
  uint8_t noise, sflags;
} Stat;
typedef struct {
  Source src;
  const RcAttr *attrs;
  RcDomNode *n;
  const RcFact *f;
  Stat *st;
  uint32_t *dropped;
  size_t count;
  uint64_t fallback, hidden;
  bool teasers;
  int kind;
  bool section, revealed, answers, article, keep_teasers, keep_fallback, reveal,
      relaxed, shows_main;
} Page;
enum Noise {
  CLEAN,
  COMPANION,
  SHARE,
  TEASERS,
  LINKS,
  FOOTER,
  COMMENTS,
  BANNER,
  CONTROL,
  UNSEEN,
  FARM,
  LINK_LINE
};
_Static_assert(CLEAN == 0 && COMPANION == 1 && SHARE == 2 && TEASERS == 3 &&
                   LINKS == 4 && FOOTER == 5 && COMMENTS == 6 && BANNER == 7 &&
                   CONTROL == 8 && UNSEEN == 9,
               "Noise enum must match NOISE_LUT");

static inline uint8_t noise(uint64_t v) {
  return NOISE_LUT[(v >> NOISE_SHIFT) & 511];
}

static bool is_noise(Page *p, Stat *t, uint32_t flags, bool is_section) {
  if ((t->has & (F_H1 | F_MAIN | F_ARTICLE)) || (t->sflags & SF_CONTENT))
    return false;
  bool links = t->link * 5 >= t->text * 2;
  if ((flags & F_HEADER) && !(flags & F_IN_CONTENT) && t->prose < 200)
    return true;
  switch (t->noise) {
  case TEASERS:
    return links && !p->relaxed &&
           (!p->keep_teasers || !(flags & F_IN_CONTENT) ||
            !(t->has & F_HEADING));
  case LINKS:
    return links && !p->relaxed &&
           !(t->prices && t->links && t->text >= 40 && t->text < 1200 &&
             (t->has & F_BLOCK));
  case FOOTER:
  case SHARE:
    return links && !p->relaxed;
  case BANNER:
    if (is_section && p->kind == RC_PAGE_SERVICE &&
        ((flags & F_IN_LINK) || (flags & F_HEADING)))
      return false;
    return t->text < 1200 && !(is_section && (t->has & F_HEADING) &&
                               t->text >= 100 && !(t->has & F_FIELD));
  case UNSEEN:
    return !(t->has & F_HEADING);
  case CONTROL:
    return true;
  default:
    return false;
  }
}

static void analyze(Page *p, bool all) {
  RcDomNode *n = p->n;
  Stat *st = p->st;
  p->count = 0;
  p->revealed = false;
  p->fallback = p->hidden = 0;
  p->teasers = false;
  memset(st, 0, n[0].end * sizeof(*st));
  const int kind = p->kind;
  for (uint32_t i = n[0].end - 1; i; i--) {
    Stat *t = &st[i];
    uint32_t f = p->f[i].flags;
    if (n[i].kind) {
      uint64_t weight = p->f[i].weight;
      t->text = weight;
      t->has = f;
      t->prices = !!(f & F_PRICE);
      n[i].drop = !!(f & F_IGNORE);
      if (n[i].drop)
        continue;
      Stat *parent = &st[n[i].parent];
      parent->has |= f;
      parent->prices += t->prices;
      parent->text += weight;
      if (f & F_IN_LINK) {
        parent->link += t->link = weight;
        if (weight >= 80 && kind == RC_PAGE_SERVICE)
          parent->prose += t->prose = weight;
      } else if (weight >= 20 || (f & F_IN_PRE)) {
        t->own = t->prose = weight;
        parent->own += weight;
        parent->prose += weight;
      }
      continue;
    }
    uint64_t v = (f & F_IN_PRE) ? 0 : n[i].bits;
    bool is_person = (f & F_PERSON) != 0;
    bool is_concealed = (f & F_HIDDEN) != 0;
    bool is_panel = ((v & V_PANEL) || (f & F_PANEL));
    bool is_modal = (v & V_MODAL) != 0;
    bool is_section =
        ((kind == RC_PAGE_SERVICE || kind == RC_PAGE_COLLECTION ||
          kind == RC_PAGE_LISTING) &&
         !(v & (V_BANNER_BUT_PROMO | V_BAR))) ||
        (kind == RC_PAGE_PRODUCT && (f & F_IN_CONTENT) &&
         !(v & V_BANNER_BUT_MODAL));
    uint8_t tn = v ? noise(v) : CLEAN;
    t->noise = tn;
    bool is_foreign =
        (kind == RC_PAGE_FORUM && ((v & V_THREAD) || is_person ||
                                   (p->answers && tn == COMMENTS))) ||
        (kind == RC_PAGE_PRODUCT && (v & V_SHOP)) ||
        ((kind == RC_PAGE_COLLECTION || kind == RC_PAGE_LISTING) &&
         (v & V_LIST)) ||
        (kind != RC_PAGE_ARTICLE && kind != RC_PAGE_DOCUMENTATION &&
         tn == FOOTER);
    if ((n[i].traits & T_RELATED) &&
        (kind == RC_PAGE_COLLECTION || kind == RC_PAGE_PRODUCT) &&
        t->text >= 40 && !(t->has & F_H1))
      is_foreign = true;
    t->sflags = (uint8_t)(
        ((f & (F_MAIN | F_ARTICLE)) ? SF_CONTENT : 0) |
        (is_foreign ? SF_FOREIGN : 0) |
        (is_concealed ? SF_CONCEALED : 0) |
        (is_panel ? SF_PANEL : 0) |
        (is_modal ? SF_MODAL : 0) |
        ((v & V_WINDOW) ? SF_WINDOW : 0));
    t->links += (f & F_LINK) != 0;
    t->prices += (f & F_PRICE) != 0;
    if ((f & F_BLOCK) && t->own >= 60 && t->link * 2 < t->text)
      t->paragraphs += t->own;
    t->has |= f;
    bool extra = false, hidden = false;
    if (__builtin_expect(is_concealed, 0)) {
      bool list = kind == RC_PAGE_COLLECTION ||
                  (kind == RC_PAGE_SERVICE && is_panel);
      bool twin =
          (n[i].traits & T_TWIN) && !is_modal && !(t->has & F_FIELD) &&
          (t->has & F_HEADING) &&
          (list ? t->text >= 200
                : ((kind == RC_PAGE_SERVICE || kind == RC_PAGE_PRODUCT) &&
                   t->text - t->link >= 300 && t->link * 2 < t->text));
      extra = !(t->has & F_FIELD) && !is_modal && !is_panel && !p->reveal &&
              t->prose >= 200 && t->link * 2 < t->text &&
              kind != RC_PAGE_ARTICLE && kind != RC_PAGE_DOCUMENTATION;
      p->revealed |= extra;
      hidden = !twin && !extra &&
               !(p->relaxed && t->prices >= 3 && !is_modal) &&
               !(p->shows_main && (f & F_IN_CONTENT) && !is_modal) &&
               !((p->reveal || is_panel) && !is_modal && t->prose >= 40 &&
                 t->link * 2 < t->text);
    }
    n[i].drop = (f & F_IGNORE) ||
                (!all && ((f & F_NAV) ||
                          ((f & F_ASIDE) && !(v & V_CALLOUT) && !p->relaxed) ||
                          ((f & F_FALLBACK) && !p->keep_fallback) || hidden ||
                          is_noise(p, t, f, is_section)));
    Stat *a = &st[n[i].parent];
    if (n[i].drop) {
      if (f & F_FALLBACK)
        p->fallback += t->text;
      if ((f & F_HIDDEN) && !is_modal)
        p->hidden += t->prose;
      p->teasers |= tn == TEASERS;
      a->has |= f & (F_FIELD | F_NAV);
      continue;
    }
    a->text += t->text;
    a->link += t->link;
    a->prose += t->prose;
    a->links += t->links;
    a->prices += t->prices;
    a->paragraphs += t->paragraphs;
    a->has |= t->has;
    if (!(f & F_BLOCK))
      a->own += t->own;
  }
}

static void adjust(Page *p, uint32_t i, bool restore) {
  Stat *t = &p->st[i];
  p->n[i].drop = !restore;
  if (restore) {
    for (;;) {
      i = p->n[i].parent;
      Stat *a = &p->st[i];
      a->text += t->text;
      a->link += t->link;
      a->prose += t->prose;
      a->paragraphs += t->paragraphs;
      a->links += t->links;
      a->prices += t->prices;
      if (!i || p->n[i].drop)
        break;
    }
  } else {
    for (;;) {
      i = p->n[i].parent;
      Stat *a = &p->st[i];
      a->text -= t->text;
      a->link -= t->link;
      a->prose -= t->prose;
      a->paragraphs -= t->paragraphs;
      a->links -= t->links;
      a->prices -= t->prices;
      if (!i || p->n[i].drop)
        break;
    }
  }
}
static void drop(Page *p, uint32_t i) {
  if (!i || p->n[i].drop)
    return;
  p->dropped[p->count++] = i;
  adjust(p, i, false);
}
static void restore(Page *p) {
  while (p->count)
    adjust(p, p->dropped[--p->count], true);
}
static bool regressed(Stat before, Stat after) {
  return after.text * 2 < before.text || after.prose * 4 < before.prose * 3;
}

#define WALK(i, r)                                                             \
  for (uint32_t i = (r) + 1; i < p->n[r].end;                                  \
       i = p->n[i].drop ? p->n[i].end : i + 1)                                 \
    if (!p->n[i].drop)
#define CHILD(i, r)                                                            \
  for (uint32_t i = (r) + 1; i < p->n[r].end; i = p->n[i].end)                 \
    if (!p->n[i].drop)
static uint32_t densest(Page *p, uint32_t root, unsigned percent, bool text) {
  uint64_t total = text ? p->st[root].text : p->st[root].prose;
  if (!total || (!text && total < 200))
    return root;
  for (;;) {
    uint32_t next = root;
    CHILD(i, root) {
      if (p->n[i].kind || (p->f[i].flags & F_NONCONTAINER))
        continue;
      if ((text ? p->st[i].text : p->st[i].prose) * 100 >= total * percent) {
        next = i;
        break;
      }
    }
    if (root == next)
      return root;
    root = next;
  }
}

static uint32_t dense_root(Page *p) {
  uint32_t main = 0, article = 0;
  WALK(i, 0) {
    if ((p->f[i].flags & F_MAIN) && (!main || p->st[i].text > p->st[main].text))
      main = i;
  }
  if (p->st[main].text < 400 && p->st[main].text * 3 < p->st[0].text)
    main = 0;
  WALK(i, main) {
    if ((p->f[i].flags & F_ARTICLE) && p->st[i].text > 0 &&
        (!article || p->st[i].text > p->st[article].text))
      article = i;
  }
  Stat a = p->st[article], total = p->st[main];
  if (article && p->kind != RC_PAGE_FORUM && a.prose >= 200 &&
      a.prose * 2 > total.prose &&
      !(p->kind == RC_PAGE_COLLECTION && a.text * 2 < total.text) &&
      (!main || (total.link - a.link) * 2 >= total.text - a.text))
    return article;
  Stat page = p->st[0];
  if (main) {
    uint64_t outside = page.paragraphs - total.paragraphs;
    if (p->kind != RC_PAGE_ARTICLE && p->kind != RC_PAGE_DOCUMENTATION &&
        outside >= 1000 && outside * 5 >= total.paragraphs * 3)
      return 0;
    return main;
  }
  uint32_t root = densest(p, 0, 75, p->kind == RC_PAGE_COLLECTION);
  Stat r = p->st[root];
  if (p->section && r.prose < 400 && r.text * 6 < page.text)
    return densest(p, 0, 75, true);
  if (r.text * 3 < page.text &&
      page.text * 2 > (page.link + page.paragraphs) * 2 + r.text &&
      (page.has & F_H1) && !(r.has & F_H1))
    return densest(p, 0, 75, true);
  return root;
}

static void drop_usurpers(Page *p) {
  if (!p->revealed)
    return;
  uint32_t chosen = dense_root(p);
  bool visible = true;
  WALK(i, 0) {
    Stat *t = &p->st[i];
    if (!(t->sflags & SF_CONCEALED) || (t->sflags & (SF_PANEL | SF_MODAL)) ||
        t->prose < 200 || t->link * 2 >= t->text)
      continue;
    if (chosen >= i && chosen < p->n[i].end)
      visible = false;
    drop(p, i);
  }
  if ((visible ? p->st[chosen].text : 0) * 2 >= p->st[dense_root(p)].text)
    restore(p);
  p->count = 0;
}

static void drop_foreign(Page *p) {
  Stat before = p->st[0];
  p->count = 0;
  WALK(i, 0) {
    Stat *t = &p->st[i];
    if (!(t->sflags & SF_FOREIGN))
      continue;
    if (p->kind == RC_PAGE_PRODUCT && (p->n[i].bits & V_REVIEW) &&
        !(t->has & F_FIELD) && t->link * 5 <= t->text &&
        t->paragraphs * 2 >= p->st[0].paragraphs &&
        ((t->has & (F_ARTICLE | F_MAIN)) || (p->n[i].bits & V_TESTIMONIAL))) {
      i = p->n[i].end - 1;
      continue;
    }
    if ((t->sflags & SF_CONTENT) || (t->has & F_H1) ||
        p->st[0].text < t->text + 200)
      continue;
    if ((t->has & (F_ARTICLE | F_MAIN)) && t->prose * 2 > p->st[0].prose)
      continue;
    if (t->noise == FOOTER && before.prose >= 2000 &&
        t->prose * 5 > before.prose)
      continue;
    drop(p, i);
  }
  if (p->kind != RC_PAGE_PRODUCT && p->st[0].text * 5 < before.text * 2)
    restore(p);
  p->count = 0;
}

static bool drop_comments(Page *p) {
  Stat before = p->st[0];
  WALK(i, 0) {
    Stat *t = &p->st[i];
    if (t->has & F_H1)
      continue;
    if (t->noise == COMMENTS ||
        ((t->noise == FOOTER || (t->sflags & SF_WINDOW)) &&
         t->paragraphs * 3 <= before.paragraphs * 2)) {
      drop(p, i);
    }
  }
  if (before.paragraphs > p->st[0].paragraphs && p->st[0].paragraphs < 200) {
    restore(p);
    return false;
  }
  p->count = 0;
  return true;
}

static bool same_class(Page *p, uint32_t a, uint32_t b) {
  Source s = p->src;
  const RcAttr *attrs = p->attrs;
  return same(get(s, p->n[a].data), get(s, p->n[b].data)) &&
         same(ATTR(&p->n[a], "class"), ATTR(&p->n[b], "class"));
}

static uint32_t text_column(Page *p, uint32_t root) {
  uint64_t total = p->st[root].paragraphs;
  if (total < 200)
    return root;
  uint32_t named = 0;
  WALK(i, root) {
    Stat *t = &p->st[i];
    if (t->paragraphs * 4 >= total * 3 && (p->f[i].flags & F_BODY) &&
        (!named || t->paragraphs * 20 >= p->st[named].paragraphs * 19))
      named = i;
  }
  if (named)
    return named;
  unsigned percent = root ? 90 : 75;
  for (;;) {
    uint32_t next = root;
    uint64_t before = 0;
    bool title = false;
    CHILD(i, root) {
      Stat *t = &p->st[i];
      if (!p->n[i].kind && !(p->f[i].flags & F_NONCONTAINER) &&
          t->paragraphs * 100 >= total * percent) {
        if (title && before * 20 >= total)
          return root;
        CHILD(j, root) {
          if (i != j && p->st[j].paragraphs > total / 10 && !p->n[j].kind &&
              same_class(p, i, j))
            return root;
        }
        next = i;
        break;
      }
      before += t->paragraphs;
      if (t->has & F_H1) {
        title = true;
        before = 0;
      }
    }
    if (next == root)
      return root;
    root = next;
  }
}
static uint32_t around_heading(Page *p, uint32_t root) {
  Stat *all = &p->st[root];
  unsigned percent = p->kind != RC_PAGE_PRODUCT && all->text < 1500 ? 75 : 50;
  WALK(i, root) {
    if (!(p->f[i].flags & F_H1))
      continue;
    for (uint32_t j = i; j != root; j = p->n[j].parent) {
      Stat *t = &p->st[j];
      if (t->paragraphs * 2 >= all->paragraphs &&
          t->text * 100 >= all->text * percent && t->prose >= 200)
        return j;
    }
    break;
  }
  return root;
}
static bool introduction(Stat *s) {
  return !s->noise && !(s->sflags & (SF_FOREIGN | SF_WINDOW)) &&
         !(s->has & (F_FIELD | F_NAV)) && s->paragraphs >= 100 &&
         s->link * 2 < s->text;
}

static uint32_t join_sections(Page *p, uint32_t root) {
  for (uint32_t j = root, k = 0; j && k < 5; j = p->n[j].parent, k++) {
    uint32_t parent = p->n[j].parent;
    uint64_t added = 0;
    CHILD(i, parent) {
      if (i < j && !p->n[i].kind && introduction(&p->st[i]))
        added += p->st[i].text;
    }
    if (added * 2 > p->st[root].text * 3)
      return root;
    if (added) {
      for (uint32_t at = root; at != parent; at = p->n[at].parent) {
        CHILD(i, p->n[at].parent) {
          Stat *t = &p->st[i];
          if (i != at && !p->n[i].kind && !(i < at && introduction(t)) &&
              !((t->has & F_H1) && t->text < 300))
            drop(p, i);
        }
      }
      return parent;
    }
  }
  return root;
}
static void leading_links(Page *p, uint32_t root) {
  if (!(p->st[root].has & F_HEADING))
    return;
  Stat before = p->st[root];
  p->count = 0;
  WALK(i, root) {
    Stat *t = &p->st[i];
    if (p->f[i].flags & F_HEADING)
      break;
    if (!t->text || (t->has & F_HEADING))
      continue;
    if (t->link * 5 >= t->text * 4 && t->link <= t->links * 40ULL &&
        !(t->has & F_SOURCE))
      drop(p, i);
    else if (p->n[i].kind)
      break;
  }
  if (regressed(before, p->st[root]))
    restore(p);
  p->count = 0;
}

static bool companions(Page *p, uint32_t root) {
  Stat before = p->st[root];
  uint64_t linked = 0;
  unsigned farms = 0;
  uint32_t first = 0, last = 0;
  WALK(i, root) {
    Stat *t = &p->st[i];
    uint32_t f = p->f[i].flags;
    if (p->n[i].kind || (t->sflags & SF_CONTENT) ||
        (t->has & (F_H1 | F_SOURCE | F_QUOTE)) || t->prose * 4 >= before.prose)
      continue;
    if (t->noise == COMPANION || t->noise == SHARE || t->noise == TEASERS ||
        (f & F_CAPTION) ||
        (t->text < 120 && ((f & F_TIME) || (p->n[i].bits & V_STAMP)))) {
      drop(p, i);
      continue;
    }
    if ((f & F_BLOCK) && !t->paragraphs && t->links >= 5 &&
        t->link * 5 >= t->text * 4 && t->link < t->links * 100ULL) {
      if (!(p->kind == RC_PAGE_SERVICE && t->text * 5 >= before.text)) {
        farms++;
        t->noise = FARM;
      }
      i = p->n[i].end - 1;
      continue;
    }
    if (p->kind == RC_PAGE_PRODUCT && (f & F_GRID) &&
        !(t->has & (F_PRE | F_MEDIA)) && t->paragraphs * 5 <= t->text &&
        t->link * 5 >= t->text * 2) {
      unsigned cards = 0, other = 0;
      CHILD(j, i) {
        if (!p->st[j].text)
          continue;
        if (p->st[j].links && p->st[j].link * 5 >= p->st[j].text)
          cards++;
        else
          other++;
      }
      if (cards >= 3 && other * 4 <= cards) {
        drop(p, i);
        continue;
      }
    }
    if ((f & F_LINE) &&
        !(p->kind == RC_PAGE_SERVICE && (p->n[i].traits & T_LIST_ITEM)) &&
        t->link * 2 > t->text && t->text < 600) {
      linked += t->text;
      t->noise = LINK_LINE;
      i = p->n[i].end - 1;
    }
  }
  WALK(i, root) {
    Stat *t = &p->st[i];
    if ((t->noise == FARM && farms <= 4) ||
        (t->noise == LINK_LINE && linked * 4 <= before.text)) {
      drop(p, i);
      continue;
    }
    if ((p->f[i].flags & (F_BLOCK | F_HEADING)) == F_BLOCK && t->own >= 60 &&
        t->link * 2 < t->text) {
      if (!first)
        first = i;
      last = i;
    }
  }
  if (first) {
    WALK(i, root) {
      Stat *t = &p->st[i];
      uint32_t f = p->f[i].flags;
      if (p->n[i].kind || (t->has & (F_SOURCE | F_H1 | F_QUOTE)) ||
          (p->n[i].traits & T_SOURCE_HEADING))
        continue;
      bool head = p->n[i].end <= first,
           tail = last && i >= p->n[last].end;
      bool byline = (p->n[i].bits & V_BYLINE) || (p->n[i].traits & T_BYLINE) ||
                    (t->has & F_TIME);
      bool note = i == last && first != last && (f & F_ITALIC) && t->links &&
                  t->text < 600;
      if ((head && ((byline && t->text < 200) || (f & F_DESCRIPTION))) ||
          (tail && ((f & F_HEADING) || ((f & F_ITALIC) && t->text < 200))) ||
          note)
        drop(p, i);
    }
  }
  if (regressed(before, p->st[root])) {
    restore(p);
    return false;
  }
  p->count = 0;
  return true;
}

static uint32_t trimmed(Page *p, int path, uint8_t *whole) {
  *whole = 0;
  drop_usurpers(p);
  drop_foreign(p);
  bool trim =
      path != -2 && (p->kind == RC_PAGE_ARTICLE || p->kind == RC_PAGE_SERVICE ||
                     p->kind == RC_PAGE_PRODUCT);
  bool story = p->article;
  if (!story && p->kind == RC_PAGE_ARTICLE && (p->st[0].has & F_ARTICLE)) {
    WALK(i, 0) {
      if ((p->f[i].flags & F_ARTICLE) && (p->st[i].has & F_H1) &&
          p->st[i].prose >= 1500) {
        story = true;
        break;
      }
    }
  }
  if (trim && !story) {
    WALK(i, 0) {
      if (p->st[i].noise == COMMENTS &&
          p->st[i].paragraphs * 2 > p->st[0].paragraphs) {
        trim = false;
        break;
      }
    }
  }
  if (trim && p->kind == RC_PAGE_ARTICLE)
    trim = drop_comments(p);
  uint32_t root = dense_root(p);
  leading_links(p, root);
  if (p->kind == RC_PAGE_COLLECTION || p->kind == RC_PAGE_LISTING)
    return join_sections(p, around_heading(p, root));
  if (p->kind == RC_PAGE_SERVICE || p->kind == RC_PAGE_PRODUCT)
    root = around_heading(p, root);
  if (!trim)
    return root;
  uint32_t short_body = 0, first = 0, longest = 0, titled = 0, outer_end = 0,
           body_end = 0;
  uint64_t inside = 0;
  WALK(i, 0) {
    Stat *t = &p->st[i];
    if (i >= body_end && (p->f[i].flags & F_BODY)) {
      body_end = p->n[i].end;
      if (!short_body && t->text >= 80 && t->text < 200 &&
          t->link * 5 <= t->text)
        short_body = i;
      else
        short_body = UINT32_MAX;
    }
    if (p->article && (p->f[i].flags & F_ARTICLE)) {
      bool nested = i < outer_end;
      if (!nested) {
        inside += t->prose;
        outer_end = p->n[i].end;
      }
      if (t->prose < 200)
        continue;
      if (!longest || t->prose > p->st[longest].prose)
        longest = i;
      if (nested)
        continue;
      if (!first)
        first = i;
      if ((t->has & F_H1) && (!titled || t->prose > p->st[titled].prose))
        titled = i;
    }
  }
  if (short_body && short_body != UINT32_MAX &&
      p->st[0].paragraphs - p->st[short_body].paragraphs < 200) {
    *whole = 1;
    return short_body;
  }
  uint32_t lead =
      titled ? titled
             : (first && first == longest && p->st[first].prose * 5 >= inside
                    ? first
                    : 0);
  if (lead && p->st[lead].prose * 2 >= p->st[longest].prose &&
      p->st[lead].prose > p->st[0].prose - inside)
    root = lead;
  uint32_t column = (p->kind == RC_PAGE_PRODUCT && (p->st[root].has & F_H1))
                        ? root
                        : text_column(p, root);
  Stat a = p->st[column], b = p->st[root];
  if (a.paragraphs < 200 || a.link * 2 >= a.text ||
      a.paragraphs * 3 < b.text - b.link || (root && b.link * 2 >= b.text))
    return root;
  return companions(p, column) ? densest(p, column, 95, false) : column;
}

static _Thread_local Stat *tl_st;
static _Thread_local uint32_t *tl_dropped;
static _Thread_local uint8_t *tl_saved;
static _Thread_local size_t tl_cap;
static _Thread_local bool tl_distill_in_use;

int rc_dom_distill(const uint8_t *src, const uint8_t *decoded, size_t split,
                   const RcAttr *attrs, RcDomNode *nodes, size_t len,
                   const RcFact *facts, const RcSignals *signals, int keep_all,
                   uint32_t *root, uint8_t *whole) {
  if (!len || nodes[0].end != len)
    return -1;
  bool heap_tmp = len > TL_MAX_DISTILL || tl_distill_in_use;
  Stat *st = NULL;
  uint32_t *dropped = NULL;
  if (heap_tmp) {
    st = len <= SIZE_MAX / sizeof(Stat) ? malloc(len * sizeof(Stat)) : NULL;
    dropped = keep_all ? NULL : malloc(len * sizeof(uint32_t));
  } else {
    if (len > tl_cap) {
      size_t ncap = tl_cap ? tl_cap : 1024;
      while (ncap < len)
        ncap *= 2;
      if (ncap > TL_MAX_DISTILL)
        ncap = TL_MAX_DISTILL;
      Stat *nst = realloc(tl_st, ncap * sizeof(Stat));
      if (!nst)
        return -1;
      tl_st = nst;
      uint32_t *ndrop = realloc(tl_dropped, ncap * sizeof(uint32_t));
      if (!ndrop)
        return -1;
      tl_dropped = ndrop;
      uint8_t *nsav = realloc(tl_saved, ncap * sizeof(uint8_t));
      if (!nsav)
        return -1;
      tl_saved = nsav;
      tl_cap = ncap;
    }
    tl_distill_in_use = true;
    st = tl_st;
    dropped = tl_dropped;
  }
  Page page = {.src = {src, decoded, split},
               .attrs = attrs,
               .n = nodes,
               .f = facts,
               .kind = classify(signals),
               .st = st,
               .dropped = dropped};
  Page *p = &page;
  if (!p->st || (!keep_all && !p->dropped)) {
    if (heap_tmp) {
      free(p->st);
      free(p->dropped);
    } else {
      tl_distill_in_use = false;
    }
    return -1;
  }
  *whole = 0;
  p->section = signals->hints & 1024;
  p->answers = signals->hints & 256;
  p->article = signals->hints & (128 | 512);
  analyze(p, keep_all);
  *root = 0;
  if (!keep_all) {
    uint64_t fallback = p->fallback, hidden = p->hidden;
    uint32_t candidate;
    if (p->teasers) {
      Stat main = p->st[dense_root(p)];
      if (main.prose < 200 || main.prose * 5 < main.text * 2) {
        p->keep_teasers = true;
        analyze(p, false);
      }
    }
    *root = trimmed(p, signals->path, whole);
    uint64_t size = p->st[*root].text;
    if (size < 500 && fallback > size * 2 && (fallback >= 500 || size < 40)) {
      p->keep_fallback = true;
      analyze(p, false);
      *root = trimmed(p, signals->path, whole);
      size = p->st[*root].text;
    }
    if (size < 500 && hidden > size && (hidden >= 500 || size < 40)) {
      p->reveal = true;
      analyze(p, false);
      *root = trimmed(p, signals->path, whole);
      size = p->st[*root].text;
    }
    if (size < 200 && !*whole &&
        !(page.kind == RC_PAGE_COLLECTION && p->st[*root].prices &&
          p->st[*root].text >= 40)) {
      uint8_t *saved = heap_tmp ? malloc(len) : tl_saved;
      if (!saved) {
        free(p->st);
        free(p->dropped);
        return -1;
      }
      for (size_t i = 0; i < len; i++)
        saved[i] = nodes[i].drop;
      p->relaxed = true;
      bool use = false;
      for (int k = 0; k < 2; k++) {
        p->shows_main = k;
        analyze(p, false);
        candidate = dense_root(p);
        Stat t = p->st[candidate];
        if ((!k && t.text - t.link >= 200) || t.prices >= 3) {
          use = true;
          *root = candidate;
          break;
        }
      }
      if (!use)
        for (size_t i = 0; i < len; i++)
          nodes[i].drop = saved[i];
      if (heap_tmp)
        free(saved);
    }
  }
  if (heap_tmp) {
    free(p->st);
    free(p->dropped);
  } else {
    tl_distill_in_use = false;
  }
  return page.kind;
}
