#ifndef RC_DOM_DISTILL_H
#define RC_DOM_DISTILL_H
#include "md_engine.h"

enum RcPageType {
  RC_PAGE_ARTICLE,
  RC_PAGE_DOCUMENTATION,
  RC_PAGE_SERVICE,
  RC_PAGE_FORUM,
  RC_PAGE_COLLECTION,
  RC_PAGE_LISTING,
  RC_PAGE_PRODUCT
};

typedef struct {
  uint32_t off, len;
} RcSpan;
typedef struct {
  RcSpan key, value;
} RcAttr;
typedef struct {
  uint64_t bits;
  RcSpan data;
  uint32_t first, count, parent, end, prev, rank;
  uint8_t kind, drop, selected, last;
  uint32_t traits;
  uint8_t tag_id;
} RcDomNode;
typedef struct {
  RcDomNode *nodes;
  RcAttr *attrs;
  size_t len, cap, nattrs, acap;
} RcArena;
typedef struct {
  RcSpan key, value;
  int32_t a, b;
  uint8_t op, join, neg;
} RcTest;

int rc_dom_parse(const uint8_t *src, size_t len, RcArena *out);
void rc_dom_free(RcArena *arena);
int rc_dom_select(const uint8_t *src, const uint8_t *decoded, size_t split,
                  RcDomNode *nodes, size_t len, const RcAttr *attrs,
                  const uint8_t *selector, const RcTest *tests, size_t count);
typedef struct {
  uint32_t flags, weight;
} RcFact;
typedef struct {
  uint64_t own, linked, paragraphs, prices, products, carts, forum, posts,
      manual, code, articles;
  int32_t path;
  uint32_t hints;
} RcSignals;
int rc_dom_distill(const uint8_t *src, const uint8_t *decoded, size_t split,
                   const RcAttr *attrs, RcDomNode *nodes, size_t len,
                   const RcFact *facts, const RcSignals *signals, int keep_all,
                   uint32_t *root, uint8_t *whole);
#endif
