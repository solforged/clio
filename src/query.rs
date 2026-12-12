use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum QueryError {
    #[error("unterminated quoted string in query")]
    UnterminatedQuote,
    #[error("invalid year filter: {0}")]
    InvalidYear(String),
    #[error("empty clause after prefix: {0}")]
    EmptyClause(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Query {
    pub clauses: Vec<Clause>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Clause {
    pub negated: bool,
    pub predicate: Predicate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Predicate {
    Text { text: String },
    Field { key: FieldKey, value: FieldValue },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKey {
    Artist,
    AlbumArtist,
    Album,
    Title,
    Composer,
    Performer,
    Sung,
    Conductor,
    Arranger,
    Producer,
    Engineer,
    Work,
    Genre,
    Label,
    Format,
    Idiom,
    Provenance,
    Year,
    Added,
    /// User-defined flexible attribute (e.g. `soundtrack:game`, `mood:rainy`).
    Attr(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldValue {
    Text { value: String },
    Regex { pattern: String },
    Year(YearFilter),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct YearFilter {
    pub start: Option<i32>,
    pub end: Option<i32>,
}

impl Query {
    pub fn parse(input: &str) -> Result<Self, QueryError> {
        let tokens = tokenize(input)?;
        let mut clauses = Vec::with_capacity(tokens.len());
        for token in tokens {
            clauses.push(parse_clause(&token)?);
        }
        Ok(Self { clauses })
    }
}

fn parse_clause(token: &str) -> Result<Clause, QueryError> {
    if let Some(rest) = token.strip_prefix('-') {
        if rest.is_empty() {
            return Err(QueryError::EmptyClause("-".to_string()));
        }
        return Ok(Clause {
            negated: true,
            predicate: parse_predicate(rest)?,
        });
    }

    if let Some((head, rest)) = token.split_once(':')
        && head.eq_ignore_ascii_case("not")
    {
        if rest.is_empty() {
            return Err(QueryError::EmptyClause("not:".to_string()));
        }
        let predicate = if rest.contains(':') {
            parse_predicate(rest)?
        } else if matches!(rest.to_ascii_lowercase().as_str(), "lossless" | "lossy") {
            Predicate::Field {
                key: FieldKey::Format,
                value: FieldValue::Text {
                    value: rest.to_ascii_lowercase(),
                },
            }
        } else {
            Predicate::Text {
                text: rest.to_string(),
            }
        };
        return Ok(Clause {
            negated: true,
            predicate,
        });
    }

    Ok(Clause {
        negated: false,
        predicate: parse_predicate(token)?,
    })
}

fn parse_predicate(token: &str) -> Result<Predicate, QueryError> {
    let Some((raw_key, raw_val)) = split_field(token) else {
        return Ok(Predicate::Text {
            text: token.to_string(),
        });
    };

    if raw_val.is_empty() {
        return Err(QueryError::EmptyClause(format!("{raw_key}:")));
    }

    let key = parse_field_key(raw_key);
    let value = if let Some(pattern) = raw_val.strip_prefix('~') {
        if pattern.is_empty() {
            return Err(QueryError::EmptyClause(format!("{raw_key}:~")));
        }
        FieldValue::Regex {
            pattern: pattern.to_string(),
        }
    } else if key == FieldKey::Year {
        FieldValue::Year(parse_year_filter(raw_val)?)
    } else {
        FieldValue::Text {
            value: raw_val.to_string(),
        }
    };

    Ok(Predicate::Field { key, value })
}

fn parse_field_key(raw: &str) -> FieldKey {
    match raw.to_ascii_lowercase().as_str() {
        "artist" | "by" => FieldKey::Artist,
        "albumartist" | "album_artist" => FieldKey::AlbumArtist,
        "album" | "release" => FieldKey::Album,
        "title" => FieldKey::Title,
        "composer" => FieldKey::Composer,
        "performer" => FieldKey::Performer,
        "sung" => FieldKey::Sung,
        "conductor" | "conducted" => FieldKey::Conductor,
        "arranger" | "arranged" => FieldKey::Arranger,
        "producer" | "produced" => FieldKey::Producer,
        "engineer" => FieldKey::Engineer,
        "work" => FieldKey::Work,
        "genre" => FieldKey::Genre,
        "label" => FieldKey::Label,
        "format" => FieldKey::Format,
        "idiom" => FieldKey::Idiom,
        "provenance" => FieldKey::Provenance,
        "year" => FieldKey::Year,
        "added" => FieldKey::Added,
        other => FieldKey::Attr(other.to_string()),
    }
}

fn parse_year_filter(raw: &str) -> Result<YearFilter, QueryError> {
    if let Some(prefix) = raw.strip_suffix('s')
        && prefix.len() == 4
        && let Ok(base) = prefix.parse::<i32>()
        && base % 10 == 0
    {
        return Ok(YearFilter {
            start: Some(base),
            end: Some(base + 9),
        });
    }

    if let Some(v) = raw.strip_prefix(">=") {
        let year = parse_single_year(v, raw)?;
        return Ok(YearFilter {
            start: Some(year),
            end: None,
        });
    }
    if let Some(v) = raw.strip_prefix("<=") {
        let year = parse_single_year(v, raw)?;
        return Ok(YearFilter {
            start: None,
            end: Some(year),
        });
    }

    if let Some((left, right)) = raw.split_once("..") {
        if left.is_empty() && right.is_empty() {
            return Err(QueryError::InvalidYear(raw.to_string()));
        }
        let start = if left.is_empty() {
            None
        } else {
            Some(parse_single_year(left, raw)?)
        };
        let end = if right.is_empty() {
            None
        } else {
            Some(parse_single_year(right, raw)?)
        };
        if let (Some(s), Some(e)) = (start, end)
            && s > e
        {
            return Err(QueryError::InvalidYear(raw.to_string()));
        }
        return Ok(YearFilter { start, end });
    }

    let year = parse_single_year(raw, raw)?;
    Ok(YearFilter {
        start: Some(year),
        end: Some(year),
    })
}

fn parse_single_year(part: &str, original: &str) -> Result<i32, QueryError> {
    part.parse::<i32>()
        .ok()
        .filter(|&y| (0..=9999).contains(&y))
        .ok_or_else(|| QueryError::InvalidYear(original.to_string()))
}

fn split_field(token: &str) -> Option<(&str, &str)> {
    let (key, val) = token.split_once(':')?;
    if !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Some((key, val))
    } else {
        None
    }
}

/// Splits a query on whitespace while preserving quotes (including inside `key:"quoted val"`).
fn tokenize(input: &str) -> Result<Vec<String>, QueryError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }

    if in_quotes {
        return Err(QueryError::UnterminatedQuote);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_clauses_decades_negation_and_flex_attrs() {
        let q = Query::parse(
            r#"composer:"Justin E. Bell" year:1990s soundtrack:game -format:mp3 not:lossy tyranny"#,
        )
        .unwrap();
        assert_eq!(q.clauses.len(), 6);
        assert_eq!(
            q.clauses[0],
            Clause {
                negated: false,
                predicate: Predicate::Field {
                    key: FieldKey::Composer,
                    value: FieldValue::Text {
                        value: "Justin E. Bell".to_string()
                    },
                },
            }
        );
        assert_eq!(
            q.clauses[1],
            Clause {
                negated: false,
                predicate: Predicate::Field {
                    key: FieldKey::Year,
                    value: FieldValue::Year(YearFilter {
                        start: Some(1990),
                        end: Some(1999),
                    }),
                },
            }
        );
        assert_eq!(
            q.clauses[2],
            Clause {
                negated: false,
                predicate: Predicate::Field {
                    key: FieldKey::Attr("soundtrack".to_string()),
                    value: FieldValue::Text {
                        value: "game".to_string()
                    },
                },
            }
        );
        assert!(q.clauses[3].negated);
        assert_eq!(
            q.clauses[4],
            Clause {
                negated: true,
                predicate: Predicate::Field {
                    key: FieldKey::Format,
                    value: FieldValue::Text {
                        value: "lossy".to_string()
                    },
                },
            }
        );
        assert_eq!(
            q.clauses[5],
            Clause {
                negated: false,
                predicate: Predicate::Text {
                    text: "tyranny".to_string()
                },
            }
        );
    }

    #[test]
    fn parses_year_ranges_and_rejects_inverted_range() {
        let q = Query::parse("year:1970..1979 year:>=2020").unwrap();
        assert_eq!(
            q.clauses[0].predicate,
            Predicate::Field {
                key: FieldKey::Year,
                value: FieldValue::Year(YearFilter {
                    start: Some(1970),
                    end: Some(1979),
                }),
            }
        );
        assert_eq!(
            q.clauses[1].predicate,
            Predicate::Field {
                key: FieldKey::Year,
                value: FieldValue::Year(YearFilter {
                    start: Some(2020),
                    end: None,
                }),
            }
        );
        assert!(matches!(
            Query::parse("year:2020..2010"),
            Err(QueryError::InvalidYear(_))
        ));
    }

    #[test]
    fn rejects_unterminated_quote() {
        assert_eq!(
            Query::parse(r#"work:"Goldberg Variations"#),
            Err(QueryError::UnterminatedQuote)
        );
    }
}
