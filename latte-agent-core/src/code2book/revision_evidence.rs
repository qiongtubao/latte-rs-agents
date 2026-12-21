//! Preserve verified call sites when a revision needs more context than
//! fits in the article. Extra pages use the same pinned evidence as review.
use super::*;

pub(super) struct Pages {
    pub primary: Source,
    pub supporting: Vec<Source>,
    pub extra: Vec<Source>,
}

// A reviewer may request the same evidence in adjacent pages. Keep
// article anchors inline. Only newly echoed lines already present in the
// version-bound review evidence can be omitted from an oversized patch.
pub(super) fn reuse_pages(
    sources: &mut Vec<Source>,
    original: &[Source],
    retained: &[Source],
) -> bool {
    if within_support_budget(sources) || sources.len() > MAX_SUPPORTING_WINDOWS {
        return false;
    }
    let before = sources.len();
    sources.retain(|s| {
        validate_citation_range(s).is_err()
            || original.iter().any(|old| {
                old.path == s.path
                    && old.symbol == s.symbol
                    && old.start <= s.end
                    && old.end >= s.start
            })
            || !(s.start..=s.end).all(|line| {
                retained.iter().any(|page| {
                    page.path == s.path
                        && page.symbol == s.symbol
                        && (page.start..=page.end).contains(&line)
                })
            })
    });
    before != sources.len()
}

fn long(s: &Source) -> bool {
    s.end.saturating_sub(s.start) >= MAX_EXCERPT
}

// Split only the portion outside a previously validated anchor. A new
// supporting function has no anchor and must be retained in full.
fn ranges(source: &Source, anchor: Option<&Source>) -> Option<Vec<Source>> {
    if source.start == 0 || source.end.checked_sub(source.start)? >= MAX_REPAIR_FUNCTION_LINES {
        return None;
    }
    let mut pages = Vec::new();
    let mut emit = |first: usize, last: usize| {
        for start in (first..=last).step_by(MAX_EXCERPT) {
            pages.push(Source {
                start,
                end: last.min(start.saturating_add(MAX_EXCERPT - 1)),
                definition: None,
                ..source.clone()
            });
        }
    };
    if let Some(old) = anchor {
        if !source.covers_citation(old) {
            return None;
        }
        if old.start > source.start {
            emit(source.start, old.start - 1);
        }
        if old.end < source.end {
            emit(old.end + 1, source.end);
        }
    } else {
        emit(source.start, source.end);
    }
    Some(pages)
}

// A model may place the end of the pinned call in a separate supporting
// excerpt. Reassemble the primary only if the submitted union covers every
// line of the old anchor, without bridging any omitted source lines.
fn rejoin(primary: &Source, old: &Source, support: &[Source]) -> Option<Source> {
    if !long(primary) || primary.covers_citation(old) {
        return Some(primary.clone());
    }
    if primary.path != old.path
        || primary.symbol != old.symbol
        || primary.start > old.end
        || primary.end < old.start
        || validate_citation_range(old).is_err()
    {
        return None;
    }
    for line in old.start..=old.end {
        if !(primary.start..=primary.end).contains(&line)
            && !support
                .iter()
                .any(|s| old.covers_citation(s) && (s.start..=s.end).contains(&line))
        {
            return None;
        }
    }
    Some(Source {
        start: primary.start.min(old.start),
        end: primary.end.max(old.end),
        definition: None,
        ..primary.clone()
    })
}

pub(super) fn page(
    cwd: &Path,
    survey: &Survey,
    article: &Article,
    primary: &Source,
    supporting: &[Source],
) -> Option<Pages> {
    if supporting.len() > MAX_SUPPORTING_WINDOWS || !(long(primary) || supporting.iter().any(long))
    {
        return None;
    }
    let joined = rejoin(primary, &article.source, supporting)?;
    let mut result = Pages {
        primary: if long(primary) {
            article.source.clone()
        } else {
            primary.clone()
        },
        supporting: Vec::new(),
        extra: Vec::new(),
    };
    for (index, submitted) in std::iter::once(&joined).chain(supporting).enumerate() {
        if !long(submitted) {
            if index != 0 && !result.primary.covers_citation(submitted) {
                result.supporting.push(submitted.clone());
            }
            continue;
        }
        let anchor = if index == 0 {
            Some(&article.source)
        } else {
            let mut matching = article
                .supporting_sources
                .iter()
                .filter(|s| submitted.covers_citation(s));
            let old = matching.next();
            if matching.next().is_some() {
                return None;
            }
            if let Some(s) = old {
                result.supporting.push(s.clone());
            }
            old
        };
        let pages = ranges(submitted, anchor)?;
        if result.extra.len() + pages.len() > MAX_EVIDENCE_REQUESTS
            || !survey.files.contains_key(&submitted.path)
        {
            return None;
        }
        // Never trust a writer-supplied definition or split across functions.
        let raw = source_text(cwd, &survey.revision, &submitted.path).ok()?;
        let span = covering_definition(&raw, submitted).ok()??;
        for mut page in pages {
            page.definition = Some(span.clone());
            result.extra.push(page);
        }
    }
    within_support_budget(&result.supporting).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_review_pages_can_replace_new_inline_echoes() {
        let span = |symbol: &str, start, end| Source {
            path: "src/cache.c".into(),
            symbol: symbol.into(),
            start,
            end,
            definition: None,
        };
        let old = vec![span("a", 1, 24), span("b", 25, 44), span("c", 45, 68)];
        let pages = [
            span("finish", 581, 591),
            span("alloc", 347, 370),
            span("alloc", 371, 391),
        ];
        let mut submitted = old.clone();
        submitted.extend([pages[0].clone(), span("alloc", 361, 373)]);
        let mut complete = submitted.clone();
        assert!(reuse_pages(&mut complete, &old, &pages));
        assert_eq!(complete, old);
        for bad in [
            span("alloc", 372, 391),
            span("other", 371, 391),
            Source {
                path: "different.c".into(),
                ..pages[2].clone()
            },
        ] {
            let mut rows = submitted.clone();
            let mut incomplete = pages.clone();
            incomplete[2] = bad;
            reuse_pages(&mut rows, &old, &incomplete);
            assert!(!within_support_budget(&rows));
            assert_eq!(rows.last(), submitted.last());
        }
        let mut all = pages.to_vec();
        all.extend(old.clone());
        reuse_pages(&mut submitted, &old, &all);
        assert_eq!(submitted, old);
    }

    #[test]
    fn split_anchor_must_be_contiguous_and_match_the_symbol() {
        let old = Source {
            path: "entry.c".into(),
            symbol: "run".into(),
            start: 20,
            end: 43,
            definition: None,
        };
        let primary = Source {
            start: 1,
            end: 38,
            ..old.clone()
        };
        let tail = Source {
            start: 39,
            ..old.clone()
        };
        let joined = rejoin(&primary, &old, &[tail.clone()]).unwrap();
        assert_eq!((joined.start, joined.end), (1, 43));
        assert!(rejoin(
            &primary,
            &old,
            &[Source {
                start: 40,
                ..tail.clone()
            }]
        )
        .is_none());
        assert!(rejoin(
            &primary,
            &old,
            &[Source {
                symbol: "other".into(),
                ..tail
            }]
        )
        .is_none());
    }

    #[test]
    fn page_around_an_existing_call_without_losing_or_repeating_lines() {
        let source = Source {
            path: "entry.c".into(),
            symbol: "run".into(),
            start: 10,
            end: 74,
            definition: None,
        };
        for start in 10..=51 {
            let anchor = Source {
                start,
                end: start + 23,
                ..source.clone()
            };
            let pages = ranges(&source, Some(&anchor)).unwrap();
            assert!(pages.iter().all(|s| validate_citation_range(s).is_ok()));
            let mut all: Vec<_> = pages
                .iter()
                .chain([&anchor])
                .flat_map(|s| s.start..=s.end)
                .collect();
            all.sort();
            assert_eq!(all, (10..=74).collect::<Vec<_>>());
        }
        for bad in [
            Source {
                start: 9,
                end: 17,
                ..source.clone()
            },
            Source {
                symbol: "other".into(),
                end: 23,
                ..source.clone()
            },
            Source {
                start: 70,
                end: 75,
                ..source.clone()
            },
        ] {
            assert!(ranges(&source, Some(&bad)).is_none());
        }
        assert!(ranges(
            &Source {
                end: usize::MAX,
                ..source
            },
            None
        )
        .is_none());
    }
}
