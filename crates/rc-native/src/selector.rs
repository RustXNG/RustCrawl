use super::{Attr, Node, Result, Source, Span, Test};

const INVALID: &str = "invalid or unsupported CSS selector";
struct Parser<'a> {
    s: &'a str,
    i: usize,
    tests: Vec<Test>,
}
impl Parser<'_> {
    fn peek(&self) -> u8 {
        self.s.as_bytes().get(self.i).copied().unwrap_or(0)
    }
    fn eat(&mut self, b: u8) -> bool {
        if self.peek() == b {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn ws(&mut self) -> bool {
        let start = self.i;
        while self.peek().is_ascii_whitespace() {
            self.i += 1;
        }
        self.i != start
    }
    fn name(&mut self) -> Result<Span> {
        let start = self.i;
        while self.peek().is_ascii_alphanumeric() || matches!(self.peek(), b'_' | b'-' | 128..=255)
        {
            self.i += 1;
        }
        if start == self.i {
            return Err(INVALID);
        }
        Ok(Span::new(start, self.i))
    }
    fn attr(&mut self, t: &mut Test) -> Result<()> {
        self.ws();
        t.key = self.name()?;
        self.ws();
        if self.eat(b']') {
            t.op = b'?';
            return Ok(());
        }
        t.op = match self.peek() {
            b'=' => b'=',
            x @ (b'^' | b'$' | b'~' | b'*') => {
                self.i += 1;
                if x == b'*' { b'%' } else { x }
            }
            _ => return Err(INVALID),
        };
        if !self.eat(b'=') {
            return Err(INVALID);
        }
        self.ws();
        if matches!(self.peek(), b'\'' | b'"') {
            let quote = self.peek();
            self.i += 1;
            let start = self.i;
            while self.peek() != quote {
                if self.peek() == 0 {
                    return Err(INVALID);
                }
                self.i += 1
            }
            t.value = Span::new(start, self.i);
            self.i += 1;
        } else {
            t.value = self.name()?
        }
        self.ws();
        if !self.eat(b']') {
            return Err(INVALID);
        }
        Ok(())
    }
    fn parse(mut self) -> Result<Vec<Test>> {
        let mut join = b',';
        let mut neg = None;
        self.ws();
        loop {
            let mut t = Test {
                join,
                ..Test::default()
            };
            match self.peek() {
                b'*' => {
                    self.i += 1;
                    t.op = b'*';
                }
                b'.' | b'#' => {
                    t.op = self.peek();
                    self.i += 1;
                    t.value = self.name()?
                }
                b'[' => {
                    self.i += 1;
                    self.attr(&mut t)?;
                }
                b':' => {
                    self.i += 1;
                    match self.name()?.get(self.s.into()) {
                        "first-child" => {
                            t.op = b'n';
                            t.b = 1;
                        }
                        "last-child" => t.op = b'l',
                        "nth-child" if self.eat(b'(') => {
                            let end = self.i + self.s[self.i..].find(')').ok_or(INVALID)?;
                            let expr = self.s[self.i..end]
                                .split_ascii_whitespace()
                                .collect::<String>()
                                .to_ascii_lowercase();
                            self.i = end + 1;
                            t.op = b'n';
                            (t.a, t.b) = match expr.as_str() {
                                "odd" => (2, 1),
                                "even" => (2, 0),
                                _ => {
                                    if let Some((a, b)) = expr.split_once('n') {
                                        (
                                            match a {
                                                "" | "+" => 1,
                                                "-" => -1,
                                                _ => a.parse().map_err(|_| INVALID)?,
                                            },
                                            if b.is_empty() {
                                                0
                                            } else {
                                                b.parse().map_err(|_| INVALID)?
                                            },
                                        )
                                    } else {
                                        (0, expr.parse().map_err(|_| INVALID)?)
                                    }
                                }
                            };
                        }
                        "not" if neg.is_none() && self.eat(b'(') => {
                            self.ws();
                            neg = Some(self.tests.len());
                            continue;
                        }
                        _ => return Err(INVALID),
                    }
                }
                _ => {
                    t.op = b't';
                    t.key = self.name()?
                }
            }
            if neg == Some(self.tests.len()) {
                t.neg |= 1
            }
            self.tests.push(t);
            let mut space = self.ws();
            if neg.is_some() && (self.peek() == b')' || self.peek() == b',') {
                self.tests.last_mut().unwrap().neg |= 2;
                if self.eat(b',') {
                    self.ws();
                    neg = Some(self.tests.len());
                    join = 0;
                    continue;
                }
                self.i += 1;
                neg = None;
                space = self.ws();
            }
            if self.i == self.s.len() {
                if neg.is_some() {
                    return Err(INVALID);
                }
                return Ok(self.tests);
            }
            join = match self.peek() {
                x @ (b',' | b'>' | b'+' | b'~') => {
                    self.i += 1;
                    self.ws();
                    x
                }
                _ if space => b' ',
                _ => 0,
            };
            if neg.is_some() && join != 0 {
                return Err(INVALID);
            }
        }
    }
}

fn test(s: Source<'_>, node: Node, attrs: &[Attr], q: &str, t: Test) -> bool {
    let key = t.key.get(q.into());
    let v = t.value.get(q.into());
    let key = match t.op {
        b'*' => return true,
        b't' => return node.tag(s).eq_ignore_ascii_case(key),
        b'l' => return node.last != 0,
        b'n' => {
            let d = node.rank as i64 - t.b as i64;
            let a = t.a as i64;
            return if a == 0 {
                d == 0
            } else {
                d % a == 0 && d / a >= 0
            };
        }
        b'#' => "id",
        b'.' => "class",
        _ => key,
    };
    let Some(a) = node.attr(s, attrs, key) else {
        return false;
    };
    match t.op {
        b'?' => true,
        b'#' | b'=' => a == v,
        b'^' => !v.is_empty() && a.starts_with(v),
        b'$' => !v.is_empty() && a.ends_with(v),
        b'%' => !v.is_empty() && a.contains(v),
        b'.' | b'~' => a.split_ascii_whitespace().any(|x| x == v),
        _ => false,
    }
}
pub(super) fn select(s: Source<'_>, nodes: &mut [Node], attrs: &[Attr], q: &str) -> Result<()> {
    if q.len() > u32::MAX as usize {
        return Err(INVALID);
    }
    let tests = Parser {
        s: q,
        i: 0,
        tests: vec![],
    }
    .parse()?;
    for i in 1..nodes.len() {
        nodes[i].rank = nodes[nodes[i].prev as usize].rank + 1;
    }
    #[cfg(rc_has_native_kernels)]
    if crate::native_active() {
        // SAFETY: All spans index the supplied strings, and node links stay in the arena.
        let rc = unsafe {
            super::native::rc_dom_select(
                s.html.as_ptr(),
                s.decoded.as_ptr(),
                s.html.len(),
                nodes.as_mut_ptr(),
                nodes.len(),
                attrs.as_ptr(),
                q.as_ptr(),
                tests.as_ptr(),
                tests.len(),
            )
        };
        return if rc == 0 {
            Ok(())
        } else {
            Err("selector allocation failed")
        };
    }
    let mut prev = vec![false; nodes.len()];
    let mut now = prev.clone();
    let mut reach = prev.clone();
    let mut start = 0;
    while start < tests.len() {
        let mut end = start + 1;
        while end < tests.len() && tests[end].join == 0 {
            end += 1
        }
        let join = tests[start].join;
        for (i, node) in nodes.iter_mut().enumerate().skip(1) {
            if node.kind != 0 {
                continue;
            }
            let base = if matches!(join, b'~' | b'+') {
                node.prev
            } else {
                node.parent
            } as usize;
            reach[i] = join == b',' || prev[base] || matches!(join, b' ' | b'~') && reach[base];
            let (mut ok, mut neg, mut group) = (reach[i], false, true);
            for &t in &tests[start..end] {
                if !ok {
                    break;
                }
                if t.neg & 1 != 0 {
                    neg = true;
                    group = true
                }
                let hit = test(s, *node, attrs, q, t);
                if neg {
                    group &= hit
                } else {
                    ok = hit
                }
                if t.neg & 2 != 0 {
                    ok = !group;
                    neg = false
                }
            }
            now[i] = ok;
            if end == tests.len() || tests[end].join == b',' {
                node.selected |= ok as u8
            }
        }
        std::mem::swap(&mut prev, &mut now);
        start = end;
    }
    Ok(())
}
