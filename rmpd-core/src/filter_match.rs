// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! In-memory evaluation of a [`FilterExpression`] against a song, for songs
//! that are not in the database (queue items, on-demand source results).

use crate::error::{Result, RmpdError};
use crate::filter::{CompareOp, FilterExpression};
use crate::song::Song;
use std::collections::HashMap;

/// A [`FilterExpression`] with its regexes compiled, ready to match songs.
#[derive(Debug, Clone)]
pub struct CompiledFilter {
    expr: FilterExpression,
    /// Keyed by `(pattern, case_sensitive)`.
    regexes: HashMap<(String, bool), regex::Regex>,
}

impl FilterExpression {
    /// Compiles the expression's regexes for [`CompiledFilter::matches`].
    pub fn compile(&self) -> Result<CompiledFilter> {
        let mut regexes = HashMap::new();
        compile_regexes(self, &mut regexes)?;
        Ok(CompiledFilter {
            expr: self.clone(),
            regexes,
        })
    }
}

impl CompiledFilter {
    /// The expression this filter was compiled from.
    pub fn expression(&self) -> &FilterExpression {
        &self.expr
    }

    /// Whether `song`, at queue priority `priority`, matches. Mirrors
    /// `SongFilter::Match` in MPD's `song/Filter.cxx`.
    pub fn matches(&self, song: &Song, priority: u8) -> bool {
        self.matches_expr(&self.expr, song, priority)
    }

    fn matches_expr(&self, expr: &FilterExpression, song: &Song, priority: u8) -> bool {
        match expr {
            FilterExpression::Compare {
                tag,
                op,
                value,
                case_sensitive,
                negated,
            } => {
                let tag_lower = tag.to_lowercase();
                let matched = if tag_lower == "file" {
                    self.compare_str(*op, value, song.path.as_str(), *case_sensitive)
                } else if tag_lower == "any" {
                    song.tags
                        .iter()
                        .any(|(_, v)| self.compare_str(*op, value, v, *case_sensitive))
                } else {
                    let values = song.tag_values_with_fallback(&tag_lower);
                    if value.is_empty() && *op == CompareOp::Equal {
                        values.iter().all(|v| v.is_empty())
                    } else {
                        values
                            .iter()
                            .any(|v| self.compare_str(*op, value, v, *case_sensitive))
                    }
                };
                matched != *negated
            }
            FilterExpression::Base(prefix) => {
                let path = song.path.as_str();
                if prefix.is_empty() {
                    !path.is_empty()
                } else {
                    path == prefix.as_str() || path.starts_with(&format!("{prefix}/"))
                }
            }
            FilterExpression::ModifiedSince(ts) => song.last_modified >= *ts,
            FilterExpression::AddedSince(ts) => song.added_at >= *ts,
            FilterExpression::AudioFormat {
                sample_rate,
                bits,
                channels,
            } => {
                song.sample_rate.is_some()
                    && song.bits_per_sample.is_some()
                    && song.channels.is_some()
                    && sample_rate.is_none_or(|v| song.sample_rate == Some(v))
                    && bits.is_none_or(|v| song.bits_per_sample == Some(v))
                    && channels.is_none_or(|v| song.channels == Some(v))
            }
            FilterExpression::Priority(n) => priority == *n,
            FilterExpression::And(left, right) => {
                self.matches_expr(left, song, priority) && self.matches_expr(right, song, priority)
            }
            FilterExpression::Not(inner) => !self.matches_expr(inner, song, priority),
        }
    }

    /// One string comparison, mirroring `compare_sql`'s semantics but
    /// evaluated directly against an in-memory value instead of building SQL.
    fn compare_str(
        &self,
        op: CompareOp,
        pattern: &str,
        candidate: &str,
        case_sensitive: bool,
    ) -> bool {
        match op {
            CompareOp::Equal if case_sensitive => candidate == pattern,
            CompareOp::Equal => candidate.eq_ignore_ascii_case(pattern),
            CompareOp::Contains if case_sensitive => candidate.contains(pattern),
            CompareOp::Contains => candidate.to_lowercase().contains(&pattern.to_lowercase()),
            CompareOp::StartsWith if case_sensitive => candidate.starts_with(pattern),
            CompareOp::StartsWith => candidate
                .to_lowercase()
                .starts_with(&pattern.to_lowercase()),
            CompareOp::Regex => self
                .regexes
                .get(&(pattern.to_owned(), case_sensitive))
                .is_some_and(|re| re.is_match(candidate)),
        }
    }
}

/// Compiles every regex in `expr` into `regexes`.
fn compile_regexes(
    expr: &FilterExpression,
    regexes: &mut HashMap<(String, bool), regex::Regex>,
) -> Result<()> {
    match expr {
        FilterExpression::Compare {
            op: CompareOp::Regex,
            value,
            case_sensitive,
            ..
        } => {
            if let std::collections::hash_map::Entry::Vacant(slot) =
                regexes.entry((value.clone(), *case_sensitive))
            {
                slot.insert(
                    regex::RegexBuilder::new(value)
                        .case_insensitive(!*case_sensitive)
                        .build()
                        .map_err(|e| {
                            RmpdError::ParseError(format!("Invalid regular expression: {e}"))
                        })?,
                );
            }
            Ok(())
        }
        FilterExpression::And(left, right) => {
            compile_regexes(left, regexes)?;
            compile_regexes(right, regexes)
        }
        FilterExpression::Not(inner) => compile_regexes(inner, regexes),
        _ => Ok(()),
    }
}
