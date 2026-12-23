#[path = "english.rs"]
mod english;

// Group common programming vocabulary, independent of the source language.
// The original stem still participates. Alternatives share a single vote.
const VOCABULARY: &[(&str, &str)] = &[
    ("перезапуск", "restart reboot"),
    ("рестарт", "restart reboot"),
    ("паден", "crash crashes"),
    ("краш", "crash crashes"),
    ("предель", "limit max"),
    ("предел", "limit max"),
    ("шлюз", "gateway"),
    ("пул", "pool"),
    ("слот", "slot slots"),
    ("карточ", "card cards"),
    ("чат", "chat"),
    ("включ", "enabled enable"),
    ("отключ", "disabled disable"),
    ("канв", "canvas"),
    ("узел", "node"),
    ("групп", "group groups"),
    ("спис", "list"),
    ("пропус", "skip skipped"),
    ("заголов", "header headers"),
    ("параметр", "param parameter params"),
    ("аргумент", "arg args argument"),
    ("опци", "option options"),
    ("значен", "value values"),
    ("длин", "len length"),
    ("формат", "format"),
    ("кодиров", "encoding encode decode"),
    ("байт", "byte bytes"),
    ("команд", "command"),
    ("строк", "str string"),
    ("адрес", "address url"),
    ("отсутств", "missing none"),
    ("пустот", "empty none"),
    ("исходн", "original source"),
    ("источник", "source"),
    ("ноль", "zero"),
    ("размер", "size"),
    ("тип", "type isinstance"),
    ("словар", "dict"),
    ("разбор", "parse"),
    ("лож", "false"),
    ("истин", "true"),
    ("куки", "cookie cookies"),
    ("потер", "lost missing"),
    ("запрос", "request query"),
    ("ответ", "response reply"),
    ("очеред", "queue inbox"),
    ("сообщен", "message messages"),
    ("задач", "task job"),
    ("пуст", "empty"),
    ("отмен", "cancel cancellation cancelled"),
    ("пользовател", "user"),
    ("прерв", "interrupt cancel"),
    ("повтор", "retry retries retrying"),
    ("попыт", "attempt attempts"),
    ("лимит", "limit max"),
    ("огранич", "limit"),
    ("пауз", "delay backoff"),
    ("таймаут", "timeout"),
    ("ожид", "wait pending"),
    ("задерж", "delay"),
    ("ошиб", "error exception"),
    ("отказ", "reject rejected"),
    ("сбой", "failure error"),
    ("исключен", "exception"),
    ("провер", "check validate"),
    ("сохран", "save store"),
    ("запис", "write record"),
    ("загру", "load upload"),
    ("удал", "delete remove"),
    ("восстан", "restore recover"),
    ("очищ", "clear reset"),
    ("сброс", "reset"),
    ("очист", "clear"),
    ("измен", "change update"),
    ("обнов", "update refresh"),
    ("добав", "add insert"),
    ("отправ", "send dispatch"),
    ("вызов", "call invoke"),
    ("действ", "action"),
    ("выполн", "run execute"),
    ("заверш", "finish end complete"),
    ("ход", "turn"),
    ("поток", "stream thread"),
    ("событ", "event"),
    ("подпис", "subscribe"),
    ("подключ", "connect connected reconnect"),
    ("соедин", "connection"),
    ("клиент", "client"),
    ("сервер", "server"),
    ("запуск", "start"),
    ("файл", "file"),
    ("пут", "path"),
    ("вложен", "attachment attachments"),
    ("изображен", "image images"),
    ("картин", "image images"),
    ("текст", "text"),
    ("чернов", "draft"),
    ("настрой", "settings config"),
    ("данны", "data"),
    ("системн", "system"),
    ("истори", "history"),
    ("диалог", "dialog conversation"),
    ("модел", "model"),
    ("промпт", "prompt"),
    ("инструмент", "tool tools"),
    ("номер", "number counter"),
    ("ключ", "key"),
    ("приоритет", "priority"),
    ("разреш", "allow permit"),
    ("блокир", "block lock"),
    ("доступ", "access"),
    ("памят", "memory"),
    ("кэш", "cache"),
    ("скры", "hide hidden"),
    ("показ", "show display"),
    ("статус", "status"),
    ("умолчан", "default"),
    ("время", "time"),
    ("возвращ", "return"),
    ("обрыв", "disconnect interrupted"),
    ("связ", "connection link"),
    ("пробужд", "wake"),
    ("агент", "agent"),
    ("генерац", "generation generate"),
    ("редактор", "editor"),
    ("объедин", "merge coalesce"),
    ("наблюдат", "watcher watch"),
    ("исходник", "source"),
    ("анализ", "analysis analyze"),
    ("разбир", "parse"),
];

pub(super) const MAX_TERMS: usize = 24;

fn group(word: &str, extended: bool) -> Option<Vec<String>> {
    let literal = word.to_lowercase();
    let n = literal.chars().count();
    const STOP_WORDS: &[&str] = &[
        "где",
        "кто",
        "при",
        "для",
        "это",
        "что",
        "как",
        "или",
        "его",
        "если",
        "какие",
        "какой",
        "сколько",
        "когда",
        "почему",
        "уже",
        "будет",
        "между",
        "перед",
        "после",
        "the",
        "what",
        "where",
        "when",
        "which",
        "who",
        "and",
        "how",
        "does",
        "after",
        "before",
        "with",
        "for",
        "are",
        "that",
        "this",
    ];
    if STOP_WORDS.contains(&literal.as_str()) {
        return None;
    }
    if extended && literal.is_ascii() {
        return Some(match english::family(&literal) {
            Some(family) => family.split_ascii_whitespace().map(str::to_owned).collect(),
            None => vec![literal],
        });
    }
    let extra = if extended {
        super::terminology::EXTENDED
    } else {
        &[]
    };
    if let Some((stem, names)) = VOCABULARY
        .iter()
        .chain(extra)
        .filter(|(stem, _)| literal.starts_with(stem))
        .max_by_key(|(stem, _)| stem.len())
    {
        let mut terms: Vec<_> = std::iter::once(*stem)
            .chain(names.split_whitespace())
            .map(str::to_owned)
            .collect();
        if extended {
            // Preserve the original Russian stem and all reviewed translations.
            // A word contributes at most five patterns (24 × 5 fits in a u128).
            for name in names
                .split_whitespace()
                .filter_map(english::family)
                .flat_map(str::split_ascii_whitespace)
            {
                if terms.len() >= 5 {
                    break;
                }
                if !terms.iter().any(|term| term == name) {
                    terms.push(name.to_owned());
                }
            }
        }
        return Some(terms);
    }
    if literal.is_ascii() && literal.len() > 4 && literal.ends_with('s') && !literal.ends_with("ss")
    {
        return Some(vec![literal[..literal.len() - 1].to_owned(), literal]);
    }
    Some(vec![
        if n == 6 && literal.ends_with(['а', 'я', 'и', 'ы', 'у', 'е', 'ю']) {
            literal.chars().take(n - 1).collect()
        } else if !literal.is_ascii() && n >= 7 {
            literal.chars().take(n - 2).collect()
        } else {
            literal
        },
    ])
}

// Merge intersecting forms before counting documents, in either word order.
pub(super) fn concepts(query: &str, exact: bool) -> Vec<(Vec<String>, bool)> {
    // The original Markdown paths keep the compact vocabulary. The larger
    // table is opt-in via the structured bilingual and deep searches.
    query_groups(query, exact, false)
}

pub(super) fn query_groups(query: &str, exact: bool, extended: bool) -> Vec<(Vec<String>, bool)> {
    let mut groups: Vec<(Vec<String>, bool, Vec<String>)> = Vec::new();
    for word in query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| (3..=96).contains(&s.chars().count()))
        .take(MAX_TERMS)
    {
        let Some(mut names) = group(word, extended) else {
            continue;
        };
        let mut original = Vec::new();
        if exact {
            let token = word.to_lowercase();
            let len = token.chars().count();
            original.push(if len >= 7 && !word.is_ascii() {
                token.chars().take(len - 2).collect()
            } else {
                token
            });
        }
        let mut code = word.chars().skip(1).any(char::is_uppercase)
            || word.chars().all(|c| c.is_ascii_digit());
        groups.retain(|(prev, important, raw)| {
            if prev.iter().any(|name| names.contains(name))
                || raw.iter().any(|name| original.contains(name))
            {
                names.extend_from_slice(prev);
                original.extend_from_slice(raw);
                code |= important;
                false
            } else {
                true
            }
        });
        groups.push((names, code, original));
    }
    groups
        .into_iter()
        .map(|(names, code, original)| {
            let mut terms = if exact { original } else { names };
            terms.sort();
            terms.dedup();
            (terms, code)
        })
        .collect()
}

// Use the original casing to distinguish endTurn from return. Non-ASCII
// search stems can also match the beginning of inflected words.
fn boundary(line: &str, at: usize) -> bool {
    if at == 0 || at == line.len() {
        return true;
    }
    let Some((before, after)) = line.split_at_checked(at) else {
        return false;
    };
    let (a, b) = (
        before.chars().next_back().unwrap(),
        after.chars().next().unwrap(),
    );
    !a.is_alphanumeric() || !b.is_alphanumeric() || a.is_lowercase() && b.is_uppercase()
}

// This only ranks textual hints. It makes no claim about control flow.
fn relevance(line: &str, local: u32, nearby: u32) -> u32 {
    let text = line.trim_start();
    let strength = nearby * 3 + local * 2;
    if [
        "//",
        "#",
        "/*",
        "*",
        "<",
        "constructor(",
        "class ",
        "struct ",
        "public ",
        "private ",
        "internal ",
    ]
    .iter()
    .any(|p| text.starts_with(p))
        || text.contains(" class ")
        || text.starts_with(['"', '\''])
        || text.contains("= \"") && !text.contains("==") && !text.contains("(\"")
    {
        return strength / 2;
    }
    let decision = [
        "if ", "if(", "else if", "case ", "match ", "while ", "for ", "foreach ",
    ]
    .iter()
    .any(|p| text.starts_with(p))
        || text.contains("=>") && !text.contains("public ")
        || text.starts_with("return ") && text.contains(" ? ") && text.contains(" : ")
        || text.contains("&&")
        || text.contains("||");
    if decision {
        strength + nearby + local
    } else if text.contains(['(', '=']) || text.starts_with("return ") {
        strength + nearby
    } else {
        strength
    }
}

// Scan all words together. A repeated occurrence (including an alias) within
// the same neighborhood never counts as another independent concept.
pub(super) struct Matcher {
    search: aho_corasick::AhoCorasick,
    weights: Vec<(usize, u32)>,
}

impl Matcher {
    pub(super) fn new(
        patterns: &[String],
        weights: Vec<(usize, u32)>,
    ) -> Result<Self, crate::Failure> {
        Ok(Self {
            search: aho_corasick::AhoCorasick::new(patterns)?,
            weights,
        })
    }

    fn score(&self, mut bits: u128) -> u32 {
        let mut best = [0u32; MAX_TERMS];
        while bits != 0 {
            let (group, weight) = self.weights[bits.trailing_zeros() as usize];
            best[group] = best[group].max(weight);
            bits &= bits - 1;
        }
        best.iter().sum()
    }

    fn matches(&self, line: &str, lower: &str) -> (u128, usize) {
        let mut matches = self.search.find_overlapping_iter(lower);
        let Some(initial) = matches.next() else {
            return (0, 0);
        };
        // Lowercasing may expand a character, e.g. capital dotted I.
        let shifted = line.len() != lower.len()
            || (!line.is_ascii()
                && line.chars().any(|c| {
                    !c.is_ascii()
                        && c.is_uppercase()
                        && c.len_utf8() != c.to_lowercase().map(char::len_utf8).sum::<usize>()
                }));
        let offsets = shifted.then(|| {
            let mut offsets = Vec::with_capacity(lower.len() + 1);
            for (at, ch) in line.char_indices() {
                let size = ch.to_lowercase().map(char::len_utf8).sum();
                offsets.extend(std::iter::repeat_n(at, size));
            }
            offsets.push(line.len());
            offsets
        });
        let original = |at: usize| offsets.as_ref().map_or(at, |v| v[at]);
        let mut mask = 0u128;
        let mut first = None;
        for m in std::iter::once(initial).chain(matches) {
            let part = &lower[m.range()];
            let matched = boundary(line, original(m.start()))
                && (!part.is_ascii() || boundary(line, original(m.end())));
            if matched {
                mask |= 1 << m.pattern().as_usize();
                first.get_or_insert(original(m.start()));
            }
        }
        (mask, first.unwrap_or(0))
    }

    pub(super) fn filename(&self, path: &str) -> u32 {
        let file = std::path::Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        self.score(self.matches(file, &file.to_lowercase()).0)
    }

    pub(super) fn decision(
        &self,
        file: &str,
        name: &str,
        body: &str,
    ) -> Option<(u32, usize, String)> {
        let language = crate::syntax::language(file)?;
        let last = body.lines().count() as u32;
        let target = |d: &crate::syntax::Def| {
            d.name == name
                && d.line == 1
                && d.end == last
                && matches!(d.kind.as_str(), "function" | "method" | "constructor")
        };
        let mut guards = Vec::new();
        let mut inspect = |source: &str| {
            let mut skip = 0;
            let mut active: Vec<(std::ops::Range<usize>, usize)> = Vec::new();
            let parsed = crate::syntax::inspect(language, source, |owner, node| {
                if !target(owner) || node.start_byte() < skip || node.is_extra() {
                    return;
                }
                while active
                    .last()
                    .is_some_and(|(span, _)| node.start_byte() >= span.end)
                {
                    active.pop();
                }
                // Anonymous callbacks don't introduce a new named owner.
                if anonymous(node) {
                    skip = node.end_byte();
                } else if let Some(condition) = branch_condition(node)
                    && !condition.has_error()
                {
                    let end = condition
                        .next_sibling()
                        .filter(|n| matches!(n.kind(), ")" | ":" | "switch" | "?"))
                        .unwrap_or(condition)
                        .end_byte();
                    active.push((condition.byte_range(), guards.len()));
                    guards.push((node.start_position().row, node.start_byte()..end, 0u128));
                } else if node.child_count() == 0
                    && let Some((range, i)) = active.last()
                    && range.contains(&node.start_byte())
                {
                    // Score syntax leaves only. A comment inside a condition has no vote.
                    let text = &source[node.byte_range()];
                    guards[*i].2 |= self.matches(text, &text.to_lowercase()).0;
                }
            });
            parsed.defs.iter().filter(|d| target(d)).count()
        };
        // A method alone may require its class syntax. Keep its first line intact.
        let mut source = std::borrow::Cow::Borrowed(body);
        if language == "php" && !body.trim_start().starts_with("<?") {
            source = format!("<?php class Scope {{ {body}\n}}").into();
        }
        let mut count = inspect(&source);
        if count == 0 && matches!(language, "javascript" | "typescript" | "tsx" | "csharp") {
            source = format!("class Scope {{ {body}\n}}").into();
            count = inspect(&source);
        }
        if count != 1 {
            return None;
        }
        let single = guards.len() == 1;
        let (score, row, span) = guards
            .into_iter()
            .map(|(row, span, mask)| (self.score(mask), row, span))
            .min_by_key(|g| std::cmp::Reverse(g.0))?;
        if score == 0 && !single {
            return None;
        }
        let hint = &source[span];
        Some((
            score,
            row,
            hint[..hint.floor_char_boundary(200)]
                .trim()
                .replace('\n', " "),
        ))
    }

    pub(super) fn best<'a>(
        &self,
        body: &'a str,
        folded: &str,
        literal: bool,
    ) -> Option<(u32, usize, &'a str)> {
        let lines: Vec<_> = body.lines().collect();
        let masks: Vec<_> = lines
            .iter()
            .zip(folded.lines())
            .map(|(&line, lower)| self.matches(line, lower))
            .collect();
        let mut best = None;
        for (i, &(here, at)) in masks.iter().enumerate().filter(|(_, (mask, _))| *mask != 0) {
            let line = lines[i];
            let nearby = &masks[i.saturating_sub(3)..masks.len().min(i + 4)];
            let strength = if literal {
                self.score(here) * 2 + nearby.iter().map(|m| self.score(m.0)).sum::<u32>() / 2
            } else {
                relevance(
                    line,
                    self.score(here),
                    self.score(nearby.iter().fold(0, |a, b| a | b.0)),
                )
            };
            if best.is_none_or(|(s, _, _)| strength > s) {
                let start = line.floor_char_boundary(at.saturating_sub(96));
                best = Some((strength, i, &line[start..]));
            }
        }
        best
    }
}

fn anonymous(node: tree_sitter::Node<'_>) -> bool {
    match node.kind() {
        "lambda_expression"
        | "lambda"
        | "closure_expression"
        | "func_literal"
        | "anonymous_function"
        | "anonymous_method_expression" => true,
        "arrow_function" | "function_expression" | "generator_function" => !node
            .parent()
            .is_some_and(|p| p.kind() == "variable_declarator"),
        _ => false,
    }
}

fn branch_condition(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    match node.kind() {
        "conditional_expression" => node
            .child_by_field_name("condition")
            .or_else(|| node.named_child(1)),
        "switch_expression" => node
            .child_by_field_name("condition")
            .or_else(|| node.named_child(0)),
        "if_statement" | "if_expression" | "elif_clause" | "else_if_clause" | "while_statement"
        | "while_expression" | "ternary_expression" => node.child_by_field_name("condition"),
        "match_statement" => node.child_by_field_name("subject"),
        "match_expression"
        | "switch_statement"
        | "expression_switch_statement"
        | "type_switch_statement" => node
            .child_by_field_name("value")
            .or_else(|| node.child_by_field_name("condition")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn votes(query: &str, identifier: &str) -> usize {
        let tokens = crate::search::code_words(identifier).to_lowercase();
        query_groups(query, false, true)
            .into_iter()
            .filter(|(names, _)| {
                tokens
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|token| names.iter().any(|name| name == token))
            })
            .count()
    }

    #[test]
    fn english_forms_reach_abbreviations_and_compound_names() {
        for (query, identifier) in [
            ("configuration parameters", "CheckCfgParam"),
            ("cancellation token", "CancelToken"),
            ("retried jobs", "RetryJob"),
            ("writing messages", "write_msg"),
            ("failed requests", "FailReq"),
            ("dequeued items", "DequeueItem"),
        ] {
            assert_eq!(votes(query, identifier), 2, "{query}");
        }
    }

    #[test]
    fn english_transliterated_names_are_reachable_in_both_languages() {
        for (query, identifier) in [
            ("повторить задание", "PovtoritZadanie"),
            ("retried jobs", "PovtoritZadanie"),
            ("повторить задание", "retry_job"),
            ("очистить очередь", "OchistitOchered"),
            ("clear queue", "ochistit_ochered"),
            ("ochistit ochered", "ClearQueue"),
        ] {
            assert_eq!(votes(query, identifier), 2, "{query}");
        }
    }

    #[test]
    fn english_forms_cannot_multiply_a_vote_or_guess_unknown_identifiers() {
        assert_eq!(
            votes("retry retries retried повторить povtorit", "RetryPovtorit"),
            1
        );
        assert_eq!(votes("очистить clear очередь queue", "ClearQueue"), 2);
        for (query, wrong) in [
            ("encode", "Decode"),
            ("enqueue", "Dequeue"),
            ("upload", "Download"),
            ("save", "Delete"),
            ("enabled", "Disabled"),
            ("authentication", "Authorize"),
            ("povtoritX", "Retry"),
            ("xochistit", "Clear"),
            ("CFG2", "Config"),
            ("RetryJobs", "RetryJob"),
            ("LoginStatus", "LoginStatu"),
        ] {
            assert_eq!(votes(query, wrong), 0, "{query}");
        }
        assert_eq!(votes("RetryJobs", "RetryJobs"), 1);
    }

    #[test]
    fn english_expansion_is_confined_to_structured_modes() {
        for exact in [false, true] {
            let control = concepts("configuration", exact);
            assert_eq!(control, vec![(vec!["configuration".to_owned()], false)]);
        }
        let query = "configuration parameters cancel retry job queue clear message user request file write status result save process task token error argument item directory data stream";
        let groups = query_groups(query, false, true);
        assert_eq!(groups.len(), MAX_TERMS);
        assert!(groups.iter().map(|(names, _)| names.len()).sum::<usize>() <= 128);
        for word in query.split_whitespace() {
            assert!(
                groups
                    .iter()
                    .any(|(names, _)| names.iter().any(|name| name == word))
            );
        }
    }

    #[test]
    fn english_expansion_keeps_all_reviewed_translations_in_budget() {
        for &(stem, aliases) in VOCABULARY.iter().chain(super::super::terminology::EXTENDED) {
            let names = group(stem, true).unwrap();
            assert!(names.len() * MAX_TERMS <= u128::BITS as usize);
            for original in std::iter::once(stem).chain(aliases.split_whitespace()) {
                assert!(
                    names.iter().any(|name| name == original),
                    "{stem} lost {original}"
                );
            }
        }
    }

    #[test]
    fn search33_extended_terms_never_shadow_a_core_stem() {
        for (extra, _) in super::super::terminology::EXTENDED {
            assert!(
                !VOCABULARY
                    .iter()
                    .any(|(stem, _)| { extra.starts_with(stem) || stem.starts_with(extra) }),
                "{extra}"
            );
        }
    }

    #[test]
    fn search33_prefers_a_ternary_exit_to_the_nearby_assignment() {
        let matcher = Matcher::new(&["count".into()], vec![(0, 10)]).unwrap();
        let text = "var count = items.Length;\nreturn count >= limit ? Stop : Next;";
        let (_, i, _) = matcher.best(text, &text.to_lowercase(), false).unwrap();
        assert_eq!(i, 1);
    }

    fn query() -> Matcher {
        Matcher::new(&["limit".into(), "stock".into()], vec![(0, 7), (1, 3)]).unwrap()
    }

    #[test]
    fn decision29_finds_guards_inside_named_functions_and_methods() {
        let matcher = query();
        for (file, body) in [
            ("a.cs", "public void check() {\n if (limit) return;\n}"),
            ("a.js", "function check() {\n if (limit) return;\n}"),
            ("a.ts", "check(n: number) {\n if (n > limit) return;\n}"),
            ("a.tsx", "const check = () => {\n if (limit) return;\n};"),
            ("a.py", "def check(n):\n    if n > limit: return"),
            ("a.rs", "fn check(n: i32) {\n if n > limit { return; }\n}"),
            ("a.go", "func check(n int) {\n if n > limit { return }\n}"),
            ("a.cs", "check() {\n if (limit) return;\n}"),
            ("a.java", "void check() {\n if (limit) return;\n}"),
            ("a.cpp", "void check(int n) {\n if (n > limit) return;\n}"),
            (
                "a.php",
                "public function check() {\n if ($limit) return;\n}",
            ),
        ] {
            let (score, row, hint) = matcher.decision(file, "check", body).expect(file);
            assert_eq!((score, row), (7, 1), "{file}: {hint}");
            assert!(
                hint.starts_with("if") && hint.contains("limit") && !hint.contains('\n'),
                "{file}: {hint}"
            );
        }
    }

    #[test]
    fn decision29_ranks_conditions_without_the_declaration_or_trailing_comment() {
        let body = "bool check(int limit) {\n if (stock < 0) return false; // limit\n if (stock > limit) return false;\n return true; }";
        let (score, row, hint) = query().decision("a.cs", "check", body).unwrap();
        assert_eq!((score, row), (10, 2));
        assert!(hint.starts_with("if (stock > limit)"));
    }

    #[test]
    fn decision29_ignores_query_words_in_comments_inside_conditions() {
        let body =
            "void check(int x) {\n if (x /* limit */ > 0) return;\n if (stock > 0) return;\n}";
        assert_eq!(
            query().decision("a.cs", "check", body),
            Some((3, 2, "if (stock > 0)".into()))
        );
    }

    #[test]
    fn decision29_returns_to_outer_condition_after_nested_ternary() {
        let body = "function check(n) { if ((n ? a : b) > limit) return; }";
        assert_eq!(
            query().decision("a.js", "check", body),
            Some((7, 0, "if ((n ? a : b) > limit)".into()))
        );
    }

    #[test]
    fn decision29_finds_expression_decisions_on_a_shared_line() {
        for (file, body) in [
            ("a.cs", "int check(int x) => x > limit ? x : -1;"),
            ("a.cs", "int check() => limit switch { 0 => 1, _ => 0 };"),
            ("a.py", "def check(x): return x if x > limit else 0"),
            ("a.ts", "const check = (x: number) => x > limit ? x : 0;"),
            ("a.rs", "fn check() { match limit { 0 => (), _ => () } }"),
            ("a.go", "func check() { switch limit { case 0: return } }"),
        ] {
            let (score, row, hint) = query().decision(file, "check", body).expect(file);
            assert_eq!((score, row), (7, 0), "{file}: {hint}");
            assert!(hint.contains("limit") && !hint.contains("check"), "{hint}");
            assert_ne!(hint, "limit", "{file}: missing the decision operator");
        }
    }

    #[test]
    fn decision29_accepts_a_single_unmatched_guard() {
        let body = "def check(n):\n    if n <= 0:\n        return False\n    return True";
        assert_eq!(
            query().decision("a.py", "check", body),
            Some((0, 1, "if n <= 0:".into()))
        );
    }

    #[test]
    fn decision29_ignores_decoys_and_ambiguous_unmatched_guards() {
        for (file, body) in [
            ("a.cs", "void check() { if () return; }"),
            ("a.cs", "void check() {} void check(int n) { if(limit){} }"),
            ("a.cs", "void check() { Log(\"if(limit)\"); /* if(x) */ }"),
            ("a.cs", "int check() { return ++counter; }"),
            ("a.cs", "void check() { void inner() { if(limit){} } }"),
            ("a.cs", "void check() { Run(() => { if(limit){} }); }"),
            ("a.rs", "fn check() { let f = || { if limit {} }; }"),
            ("a.js", "function check() { run(() => { if(limit){} }); }"),
            (
                "a.js",
                "function check() { run(); } function other() { if (limit) return; }",
            ),
            (
                "a.py",
                "def check(n):\n    if n < 0: return 0\n    if n > 3: return 3",
            ),
        ] {
            assert_eq!(query().decision(file, "check", body), None, "{body}");
        }
    }
}
