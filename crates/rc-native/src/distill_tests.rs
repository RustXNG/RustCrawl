use super::*;

fn read(html: &str, path: &str) -> DistilledHtml {
    distill_html(
        html,
        &DistillOpts {
            url: format!("https://example.org/{path}"),
            ..Default::default()
        },
    )
    .unwrap()
}
fn select(html: &str, css: &str) -> String {
    select_html(html, css, "", true, 0).unwrap().unwrap()
}

#[test]
fn page_kinds_and_signal_priority() {
    use PageType::*;
    for (path, html, expected) in [
        ("news/an-article", "<article>report</article>", Article),
        (
            "products/book",
            "<meta property='og:type' content='article'>book",
            Product,
        ),
        ("questions/42", "<article>question</article>", Forum),
        (
            "collections/tools",
            "<script type='application/ld+json'>{\"@type\":\"ItemList\"}</script>tools",
            Collection,
        ),
        ("search/items", "<a>result</a>", Listing),
        ("docs/api", "<pre>code</pre>", Documentation),
        ("pricing", "<main>Plans</main>", Service),
        (
            "other",
            "<meta name=generator content='MkDocs'>",
            Documentation,
        ),
        ("other", "<meta name=generator content='XenForo'>", Forum),
        (
            "other",
            "<link rel=canonical href='https://example.org/forum/support'>",
            Forum,
        ),
        (
            "other",
            "<script type='application/ld+json'>{\"@type\":[\"Thing\",\"Product\"]}</script>",
            Product,
        ),
        ("other", "<p itemprop=articleBody>body</p>", Article),
        (
            "other",
            "<meta property='og:type' content='product.group'>",
            Collection,
        ),
        (
            "other",
            "<pre>x</pre><pre>x</pre><code>y</code><code>z</code>",
            Documentation,
        ),
        (
            "category/tools",
            "<p>$12</p><p>¥123</p><p>$3</p><p>45€</p><p>$5</p>",
            Collection,
        ),
    ] {
        assert_eq!(read(html, path).page_type, expected, "{path} {html}");
    }
}

#[test]
fn article_metadata_and_title() {
    let body = "A scientist describes the experiment, its limits and the next question. ".repeat(6);
    let html = format!(
        r#"<html lang="en"><head><title>Report &amp; review</title>
 <base href="/assets/"><meta name="description" content="Summary">
 <meta name=author content="Ruth"><meta name="robots" content="noindex,nofollow">
 <meta property="og:image" content="/img"><meta property="og:site_name" content="Site">
 <meta property="article:published_time" content="2024"><meta property="article:modified_time" content="2025">
 <link rel=canonical href="https://example.org/news/one"><link rel=alternate hreflang=ja href="/ja">
 <link rel=alternate type="application/rss+xml" href="/feed"><script type="application/ld+json">{{"@type":"Article"}}</script></head>
 <body><nav>menu</nav><main><h1>Report &amp; review</h1><div class="storyBody"><p>{body}</p>
 <a rel="ugc" href="file.pdf">source</a></div></main><footer>legal</footer></body></html>"#
    );
    let result = read(&html, "news/one");
    assert_eq!(result.defect, DistillDefect::None);
    let p = result.parsed;
    assert!(
        p.markdown.contains("scientist")
            && !p.markdown.contains("menu")
            && !p.markdown.contains("legal")
            && !p.markdown.contains("# Report"),
        "{}",
        p.markdown
    );
    assert_eq!(p.title, "Report & review");
    assert_eq!(p.author, "Ruth");
    assert_eq!(p.description, "Summary");
    assert_eq!(p.language, "en");
    assert_eq!(p.published, "2024");
    assert_eq!(p.modified, "2025");
    assert_eq!(p.image, "/img");
    assert_eq!(p.site_name, "Site");
    assert!(p.noindex && p.nofollow && p.has_json_ld && p.has_main_tag);
    assert_eq!(p.json_ld, [r#"{"@type":"Article"}"#]);
    assert_eq!(p.links, [(true, "file.pdf".to_owned())]);
    assert_eq!(p.feeds, ["/feed"]);
    assert_eq!(p.alternates, [("ja".to_owned(), "/ja".to_owned())]);
    let kept = distill_html(
        &html,
        &DistillOpts {
            keep_title: true,
            url: "https://example.org/news/one".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(kept.parsed.markdown.starts_with("# Report & review"));
    assert!(
        kept.parsed
            .markdown
            .contains("https://example.org/assets/file.pdf")
    );
    assert_eq!(kept.heading_count, 1);
}

#[test]
fn rollback_restores_prose() {
    let mut html = String::from("<main>");
    for i in 0..6 {
        html.push_str(&format!("<div class='bio'><p>Section {i} covers a distinct part of this lengthy narrative and includes original research.</p></div>"));
    }
    html.push_str("</main>");
    let result = read(&html, "articles/study");
    for i in 0..6 {
        assert!(
            result.parsed.markdown.contains(&format!("Section {i}")),
            "{}",
            result.parsed.markdown
        );
    }
}
#[test]
fn discussion_reviews_and_repeated_foreign_content() {
    let long =
        "Readers describe their experience with this item and how it performs in everyday use. "
            .repeat(6);
    for (path, html) in [
        (
            "articles/discuss",
            format!("<div class=comments><p>{long}</p></div>"),
        ),
        (
            "products/item",
            format!(
                "<main><h1>Item</h1><div class=reviews><article><p>{long}</p></article></div></main>"
            ),
        ),
        (
            "threads/45",
            format!(
                "<main><div class=teaser><p>{long}</p></div><p>{}</p></main>",
                "other content ".repeat(18)
            ),
        ),
    ] {
        assert!(
            read(&html, path).parsed.markdown.contains("Readers"),
            "{path}"
        )
    }
}
#[test]
fn fallback_and_concealed() {
    let long = "Substantive text for readers without JavaScript. ".repeat(16);
    for html in [
        format!("<noscript><iframe src='x' /></noscript><noscript><p>{long}</p></noscript>"),
        format!("<section hidden><p>{long}</p></section>"),
        format!("<div style='display: none'><p>{long}</p></div>"),
        format!("<aside><p>{long}</p></aside>"),
    ] {
        assert!(
            read(&html, "articles/one")
                .parsed
                .markdown
                .contains("Substantive"),
            "{html}"
        );
    }
    let html = format!(
        "<main><p>{long}</p><noscript>duplicate</noscript><div aria-hidden=true>hidden text</div></main>"
    );
    assert!(
        !read(&html, "articles/one")
            .parsed
            .markdown
            .contains("duplicate")
    );
}
#[test]
fn suspense_boundaries_and_slots() {
    let html = r#"<main>first<!--$?--><template id="B:0"></template>loading<!--/$-->middle<template id="P:1"></template>last</main>
 <div hidden id="S:0"><p>alpha</p></div><div hidden id="S:1"><span>beta</span></div>
 <script>$RC("B:0","S:0");$RS("S:1","P:1")</script>"#;
    for text in [
        select(html, "main"),
        read(html, "articles/x").parsed.markdown,
    ] {
        assert!(!text.contains("loading"));
        let mut rest = text.as_str();
        for name in ["first", "alpha", "middle", "beta", "last"] {
            rest = rest
                .split_once(name)
                .unwrap_or_else(|| panic!("{text} missing {name}"))
                .1
        }
    }
    assert_eq!(select(html, "main > p"), "alpha");
}
#[test]
fn selector_combinators_and_filters() {
    let html = r#"<main><section class="card"><p id="id" data-k="v" class="label here">one</p> text <p class="ad">two</p><p data-id="pre-middle-end">three</p></section>
 <table><tr><td>cell</td></tr></table><a>link</a> <b>bold</b></main>"#;
    for (css, want) in [
        ("main table", "cell"),
        (".card > p", "one two three"),
        ("#id", "one"),
        ("[data-k=\"v\"]", "one"),
        ("p:not(.ad)", "one three"),
        ("a, b", "link bold"),
        ("p:first-child + p", "two"),
        ("p:first-child ~ p:last-child", "three"),
        ("p:nth-child(2n+1)", "one three"),
        ("p:nth-child(-n+2)", "one two"),
        ("[data-id^=pre][data-id$='end'][data-id*=middle]", "three"),
        ("[class~=here][data-k]", "one"),
        ("section > *:not(.ad, #id)", "three"),
        ("p:not(.label.here)", "two three"),
        ("section, section p", "one text two three"),
    ] {
        assert_eq!(
            select(html, css)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            want,
            "{css}"
        )
    }
    assert_eq!(select_html(html, ".absent", "", true, 0).unwrap(), None);
    for invalid in [
        "",
        "p >",
        "[foo",
        "p:nth-child(x)",
        ":not()",
        "a,",
        "p:unknown",
    ] {
        assert!(
            select_html(html, invalid, "", true, 0).is_err(),
            "{invalid}"
        );
    }
}
#[test]
fn implied_closures_and_entities() {
    let html = "<MAIN><p>one<p>two<ul><li>A<li>B</ul><dl><dt>C<dd>D</dl><table><tr><th>X<th>Y<tr><td>T<td>U</table><select><option>a<option>b</select></MAIN>";
    for (css, v) in [
        ("main > p + p", "two"),
        ("li + li", "B"),
        ("dt + dd", "D"),
        ("tr + tr > td:last-child", "U"),
        ("option + option", "b"),
    ] {
        assert_eq!(select(html, css), v, "{css}")
    }
    let html = "<p title='fish &amp; chips'>&CounterClockwiseContourIntegral;&NotEqualTilde; &#128; &#xD800; &copy <![CDATA[&amp;]]></p>";
    assert_eq!(select(html, "[title='fish & chips']"), "∳≂̸ € � © &amp;");
}
#[test]
fn nesting_is_not_flattened() {
    let html = format!(
        "<main>{}<span>bottom</span>{}<p>after</p></main>",
        "<div>".repeat(500),
        "</div>".repeat(500)
    );
    assert_eq!(select(&html, "main div > div > span"), "bottom");
    assert_eq!(select(&html, "main > p"), "after");
    let text = read(&html, "articles/one").parsed.markdown;
    assert!(text.contains("bottom") && text.contains("after"));

    let deep = format!(
        "<main>{}<span>bottom</span>{}<p>after</p></main>",
        "<div>".repeat(4096),
        "</div>".repeat(4096)
    );
    assert_eq!(select(&deep, "main > p"), "after");
    assert!(select(&deep, "main").contains("bottom"));
    let deep_text = read(&deep, "articles/one").parsed.markdown;
    assert!(deep_text.contains("bottom") && deep_text.contains("after"));
}

#[test]
fn close_tag_dos_rejected_in_o1_and_depth_bounded() {
    let dos = format!(
        "{}<p>ok</p>{}",
        "<div>".repeat(100_000),
        "</span>".repeat(100_000)
    );
    let t0 = std::time::Instant::now();
    let distilled = distill_html(
        &dos,
        &DistillOpts {
            url: "https://example.org/articles/dos".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(1000),
        "distill_html unmatched close DoS took {elapsed:?}"
    );
    assert!(distilled.parsed.markdown.contains("ok"));

    let t1 = std::time::Instant::now();
    let parsed = parse_html_to_doc(&dos, true, 1024 * 1024).unwrap();
    let elapsed_md = t1.elapsed();
    assert!(
        elapsed_md < std::time::Duration::from_millis(1000),
        "parse_html_to_doc unmatched close DoS took {elapsed_md:?}"
    );
    assert!(parsed.markdown.contains("ok"));
}

#[test]
fn title_and_meta_decode_html_entities() {
    let html_title =
        "<head><title>Acme&reg; &amp; Co &#174; &#xAE;</title></head><body><p>body</p></body>";
    assert_eq!(read(html_title, "news/a").parsed.title, "Acme® & Co ® ®");
    assert_eq!(
        parse_html_to_doc(html_title, true, 4096).unwrap().title,
        "Acme® & Co ® ®"
    );

    let html_og = r#"<head><meta property="og:title" content="Brand&reg; &amp; More &#x2122;"><title>Fallback</title></head><body><p>body</p></body>"#;
    assert_eq!(read(html_og, "news/a").parsed.title, "Brand® & More ™");
    assert_eq!(
        parse_html_to_doc(html_og, true, 4096).unwrap().title,
        "Fallback"
    );

    let html_og_only = r#"<head><meta property="og:title" content="Brand&reg; &amp; More &#x2122;"></head><body><p>body</p></body>"#;
    assert_eq!(
        parse_html_to_doc(html_og_only, true, 4096).unwrap().title,
        "Brand® & More ™"
    );

    let html_tw = r#"<head><meta name="twitter:title" content="Tw&reg; Title"></head><body><p>body</p></body>"#;
    assert_eq!(read(html_tw, "news/a").parsed.title, "Tw® Title");
    assert_eq!(
        parse_html_to_doc(html_tw, true, 4096).unwrap().title,
        "Tw® Title"
    );
}
#[test]
fn markdown_math_code_tables_and_limits() {
    let html = r#"<main><h2>Results</h2><blockquote><p>Quote</p></blockquote><ul><li>first</li><li>second</li></ul>
 <table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>
 <pre><code class="language-rust"><span class="gutter">42</span>let x = 1;</code></pre>
 <script type="math/tex">x^2</script><math><semantics><mi>x</mi><annotation encoding="application/x-tex">\pi</annotation></semantics></math>
 <img src="/cat" alt="cat"></main>"#;
    let text = read(html, "docs/results").parsed.markdown;
    for expected in [
        "## Results",
        "> Quote",
        "- first",
        "- second",
        "| A | B |",
        "| --- | --- |",
        "```rust\nlet x = 1;\n```",
        "$x^2$",
        "$\\pi$",
        "![cat](https://example.org/cat)",
    ] {
        assert!(
            text.contains(expected),
            "{expected:?} missing from {text:?}"
        )
    }
    assert!(!text.contains("42"));
    let plain = select(html, "main");
    assert!(!plain.contains("```") && !plain.contains("##") && !plain.contains("!["));
    let opts = DistillOpts {
        max_bytes: 5,
        ..Default::default()
    };
    let result = distill_html("<p>日本文</p>", &opts).unwrap();
    assert_eq!(result.parsed.markdown, "日");
    assert!(result.parsed.truncated);
    assert_eq!(result.visible_chars, 1);
}
#[test]
fn duplicate_blocks_defects_and_qualifiers() {
    let text = "This is a repeated sentence with enough words for a distinct paragraph.";
    let result = read(
        &format!("<main><p>{text}</p><p>{text}</p></main>"),
        "news/item",
    );
    assert_eq!(result.parsed.markdown.matches(text).count(), 1);
    assert_eq!(result.repeated_words, word_count(text.as_bytes()));
    assert_eq!(
        read("<script>ignored</script>", "news/item").defect,
        DistillDefect::Empty
    );
    assert_eq!(read("<p>Tiny</p>", "news/item").defect, DistillDefect::Thin);
    assert_eq!(
        read("<title>Access denied</title>", "news/item").defect,
        DistillDefect::Blocked
    );
    let html = "<div class='has-sidebar no-ad with-cookie without-modal js-popup not-menu hide-ad'>kept</div><div class='averyveryverylongword siteAd'>removed</div>";
    assert_eq!(read(html, "articles/item").parsed.markdown, "kept");
}

#[test]
fn visible_content_survives_concealed_competition() {
    let visible =
        "This visible description explains our delivery choices and turnaround times. ".repeat(9);
    let hidden = "This is an old version of a different service entirely. ".repeat(90);
    let html = format!("<div><p>{visible}</p></div><section hidden><p>{hidden}</p></section>");
    let text = read(&html, "services").parsed.markdown;
    assert!(
        text.contains("delivery choices") && !text.contains("old version"),
        "{text}"
    );
    let html = format!(
        "<main><h1>Details</h1><div class='pane active'><p>{visible}</p></div><div class=pane hidden><h2>Returns</h2><p>{}</p></div></main>",
        "You may return the item if you are not satisfied. ".repeat(8)
    );
    let text = read(&html, "products/clock").parsed.markdown;
    assert!(
        text.contains("delivery choices") && text.contains("return the item"),
        "{text}"
    );
}

#[test]
fn leading_links_trailing_notes_and_citations() {
    let body = "Research indicates that the recent growth will continue next year. ".repeat(12);
    let html = format!(
        r#"<main><div><a href="/">Home</a><a href="/all">Archive</a></div><h1>Growth</h1>
    <p>By An Author</p><p>{body}</p>
    <h2>References</h2><ul><li><a href="/study.pdf#one">Study</a></li></ul>
    <p><em>Join our <a href="/news">newsletter</a> for more news and receive our daily briefing by email.</em></p>
    <h2>Unrelated</h2></main>"#
    );
    let text = read(&html, "news/growth").parsed.markdown;
    for keep in ["Research indicates", "References", "study.pdf"] {
        assert!(text.contains(keep), "{text}")
    }
    for drop in ["Home", "An Author", "newsletter", "Unrelated"] {
        assert!(!text.contains(drop), "{text}")
    }
}

#[test]
fn retries_recover_prices_and_teasers_but_leave_menus_out() {
    let cards = (0..12)
        .map(|i| format!("<li><a href='/{i}'>Ceramic cup {i}</a> $12</li>"))
        .collect::<String>();
    let html = format!(
        "<main><h1>Cups</h1><div hidden><ul>{cards}</ul></div><div hidden><ul><li><a>Menu</a></li></ul></div></main>"
    );
    let doc = read(&html, "category/ceramics");
    assert_eq!(doc.page_type, PageType::Collection);
    assert!(doc.parsed.markdown.contains("Ceramic cup 11"));
    let html = "<main><div class=related><h2>Places</h2><a>Map of every district available here</a></div><div class=related><a>Menu</a></div></main>";
    let doc = read(html, "");
    assert!(
        doc.parsed.markdown.contains("Map of every") && !doc.parsed.markdown.contains("Menu"),
        "{}",
        doc.parsed.markdown
    );
}

#[test]
fn broad_and_nested_suspense_and_large_raw_elements() {
    let body = "z".repeat(100_000);
    let json = format!(r#"{{"@type":"NewsArticle","data":"{body}"}}"#);
    let html = format!(
        r#"<script>{body}</script><style>{body}</style><svg><svg></svg>{body}</svg>
    <noscript><iframe src=x /></noscript><main>before<template id="B:1"></template>after</main>
    <div id="S:1" hidden>outer<template id="P:2"></template>end</div><div hidden id="S:2">inner</div>
    <script>{body}$RC("B:1","S:1");$RS("S:2","P:2")</script><script type="application/ld+json">{json}</script>"#
    );
    let doc = read(&html, "x");
    assert_eq!(doc.parsed.markdown, "beforeouterinnerendafter");
    assert_eq!(doc.parsed.json_ld, [json]);
    assert_eq!(doc.parsed.script_count, 3);
    assert_eq!(doc.page_type, PageType::Article);
}

#[test]
fn markdown_highlighters_and_display_math() {
    let html = r#"<main><pre><code class="hljs python">x</code></pre><figure class="highlight ruby"><pre>y</pre></figure>
    <pre data-lang="go">z</pre><script type="math/tex; mode=display">a^2</script><span class="MathJax">duplicate</span>
    <table><tr><th>Name</th><th>Name</th><th>Year</th></tr><tr><td>A</td><td>A</td><td>2026</td></tr></table></main>"#;
    let text = read(html, "docs/math").parsed.markdown;
    for value in [
        "```python",
        "```ruby",
        "```go",
        "$$\na^2\n$$",
        "| Name | Year |",
    ] {
        assert!(text.contains(value), "{text}")
    }
    assert!(!text.contains("duplicate"));
}

#[test]
fn decoded_tag_and_attributes_survive_selector_and_distillation() {
    let html = r#"<MAIN><H2>Title</H2><P CLASS="a&amp;b" data-key="A&#x26;B">Fish &amp; chips</P><P>Next</P></MAIN>"#;
    assert_eq!(
        select(html, r#"main > p[class="a&b"][data-key="A&B"]"#),
        "Fish & chips"
    );
    assert_eq!(select(html, "p + p:last-child"), "Next");
    assert!(
        read(html, "docs/test")
            .parsed
            .markdown
            .contains("Fish & chips")
    );
}

#[test]
fn broken_raw_openers_do_not_swallow_following_markup() {
    let html =
        "<body><![CDATA[<a href='/icon'><svg></a><main><p>Readable &amp; intact</p></main></body>";
    assert_eq!(select(html, "main"), "Readable & intact");
    assert_eq!(
        read(html, "news/story").parsed.markdown,
        "Readable & intact"
    );
}

#[test]
fn nested_paragraph_is_not_its_own_duplicate() {
    let sentence = "Mix all ingredients until the dough pulls away from the bowl.";
    let html = format!("<ol><li><p>{sentence}</p></li><li><p>{sentence}</p></li></ol>");
    let doc = read(&html, "news/recipe");
    assert_eq!(doc.parsed.markdown.matches(sentence).count(), 1);
    assert_eq!(doc.repeated_words, word_count(sentence.as_bytes()));
}

#[test]
fn sanitized_stream_pairs_slots_and_preserves_unrelated_hidden_sections() {
    let html = r#"<main><template id="B:0"></template><div>Loading content</div></main>
        <div hidden id="S:0">before<template id="P:a"></template>after</div>
        <div hidden id="S:a">middle</div><div hidden id="S:b">other</div>"#;
    assert_eq!(select(html, "main"), "beforemiddleafter");
    assert_eq!(select(html, "[id='S:b']"), "other");
}

#[test]
fn card_links_keep_their_text_without_nested_image_destinations() {
    let html = r#"<main><a href="/item"><img src="/thumb" alt="Thumbnail"><h2>Sample product</h2></a>
        <a href="/help"><img src="/help.png" alt="Help"></a></main>"#;
    let text = read(html, "shop/tools").parsed.markdown;
    assert!(
        text.contains("[Sample product](https://example.org/item)"),
        "{text}"
    );
    assert!(text.contains("[Help](https://example.org/help)"), "{text}");
    assert!(!text.contains("Thumbnail"));
}

#[test]
fn identical_cards_keep_distinct_links_and_metadata() {
    let label = "Compare technical specifications and complete installation instructions";
    let card = |id| {
        format!(
            "<article><h2>Assembly</h2><p><a href='/{id}'>{label}</a></p><pre>sample</pre></article>"
        )
    };
    let html = format!("<main>{}{}{}</main>", card(1), card(1), card(2));
    let doc = read(&html, "search/assembly");
    assert_eq!(doc.parsed.links.len(), 3);
    assert_eq!(doc.parsed.markdown.matches("Assembly").count(), 2);
    assert_eq!(doc.parsed.markdown.matches("sample").count(), 2);
    assert_eq!(doc.repeated_words, word_count(label.as_bytes()) + 2);
    for id in [1, 2] {
        assert!(doc.parsed.markdown.contains(&format!("example.org/{id}")));
    }
    assert_eq!(select(&html, "article").matches("sample").count(), 3);
}

#[test]
fn repeated_post_containers_keep_the_thread_and_exclude_widgets() {
    let post = "The assembly is secured with machine screws and washers. ".repeat(6);
    let html = format!(
        "<main><article class=post><p>First {post}</p></article><div>Most popular posts</div><article class=post><p>Second {post}</p></article></main>"
    );
    let text = read(&html, "forum/assembly").parsed.markdown;
    assert!(text.contains("First") && text.contains("Second"), "{text}");
    assert!(!text.contains("Most popular"), "{text}");
}

#[test]
fn empty_listings_distinguish_matching_summaries_from_interface_messages() {
    let body = "<noscript>You need to enable JavaScript to run this app.</noscript><ul hidden><li id=a11y-refresh-message>Selection refreshes this page.</li></ul>";
    assert_eq!(read(body, "search/items").defect, DistillDefect::Empty);
    let description =
        "Copper lamps with adjustable arms for desks and workshops. Compare finishes and sizes.";
    let html = format!(
        "<title>Copper lamps | Shop</title><meta name=description content='{description}'>{body}"
    );
    let doc = read(&html, "search/items");
    assert_eq!(doc.parsed.markdown, description);
    assert_eq!(doc.defect, DistillDefect::Thin);
    assert_eq!(
        read(
            &html.replace("Copper lamps |", "Other products |"),
            "search/items"
        )
        .defect,
        DistillDefect::Empty
    );
}

#[test]
fn decoded_long_attributes_and_unclosed_cells_keep_sibling_order() {
    let mixed = "a&amp;b&#0;x".repeat(500);
    let html = format!("<TABLE><TR><TH>A<TH>B<TR><TD title='{mixed}'>C<TD>D</TABLE>");
    assert_eq!(select(&html, "tr:nth-child(2) > td:last-child"), "D");
    assert_eq!(select(&html, r#"td[title^="a&b�x"]"#), "C");
}

#[test]
fn repeated_siblings_share_decoding_but_keep_identity() {
    let item = r#"<ARTICLE class="topic"><h2>Tea &amp; coffee</h2><P title="a&amp;b"><a href="/?a=1&amp;b=2">View item</a></P><script type="application/ld+json">{"@type":"Article"}</script></ARTICLE>"#;
    let html = format!("<main>{item} \n {item}{item}<article>Last</article></main>");
    assert_eq!(
        select(&html, "article:nth-child(3) p[title='a&b']"),
        "View item"
    );
    assert_eq!(select(&html, "article:last-child"), "Last");
    let doc = distill_html(
        &html,
        &DistillOpts {
            keep_all: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(doc.parsed.script_count, 3);
    assert_eq!(
        doc.parsed.script_bytes,
        3 * r#"{"@type":"Article"}"#.len() as u64
    );
    assert_eq!(doc.parsed.json_ld.len(), 3);
    assert_eq!(doc.parsed.links, vec![(false, "/?a=1&b=2".to_string()); 3]);
    assert_eq!(doc.parsed.markdown.matches("Tea & coffee").count(), 3);
}

#[test]
fn code_comments_are_not_discussion_widgets() {
    let body = "Read this guide before running the example in the terminal. ".repeat(15);
    let html = format!(
        r#"<article><h1>Options</h1><p>{body}</p><pre><code><span class="hljs-comment"># retain this line</span>
run example</code></pre></article><div class="comments">Unrelated responses</div>"#
    );
    let text = read(&html, "news/tutorial").parsed.markdown;
    assert!(text.contains("# retain this line"), "{text}");
    assert!(!text.contains("Unrelated responses"), "{text}");
}

#[test]
fn skipping_link_collection_preserves_rendering_and_metrics() {
    let html = r#"<MAIN><p>A <a href="https://example.org/a (b)">東京 tea</a> café</p></MAIN>"#;
    let mut opts = DistillOpts {
        keep_all: true,
        ..Default::default()
    };
    let original = distill_html(html, &opts).unwrap();
    assert_eq!(original.parsed.links.len(), 1);
    assert!(original.parsed.markdown.contains("a%20%28b%29"));
    opts.skip_links = true;
    let skipped = distill_html(html, &opts).unwrap();
    assert!(skipped.parsed.links.is_empty());
    assert_eq!(skipped.parsed.anchor_count, 1);
    assert_eq!(skipped.parsed.markdown, original.parsed.markdown);
    assert_eq!(skipped.visible_chars, original.visible_chars);
    assert_eq!(skipped.visible_weight, original.visible_weight);
}
