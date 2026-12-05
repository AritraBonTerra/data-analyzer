//! SQL text helpers and the filter/sort spec that the grid turns into a query.

use crate::{Column, ColumnKind};

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn quote_str(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// How the grid wants a frame filtered and sorted. An empty spec means "as loaded".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewSpec {
    pub sort: Vec<SortKey>,
    pub filters: Vec<Filter>,
    /// Case-insensitive substring match against every column.
    pub search: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub column: String,
    pub descending: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    pub column: String,
    pub op: FilterOp,
}

/// Values arrive as text from the UI and are cast to the column's type in SQL,
/// so `> 10` compares numerically on a number column and by date on a date column.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterOp {
    Contains(String),
    NotContains(String),
    Equals(String),
    NotEquals(String),
    GreaterThan(String),
    LessThan(String),
    Between(String, String),
    OneOf(Vec<String>),
    IsNull,
    IsNotNull,
}

impl FilterOp {
    /// Short label for filter chips, e.g. `> 10` or `contains "abc"`.
    pub fn describe(&self) -> String {
        self.describe_with(str::to_string)
    }

    /// Like [`FilterOp::describe`], with each compared value shown by
    /// `show` (text searched for is shown as typed). "Is one of" lists up
    /// to three values, then how many more: `is a, b, c +2`.
    pub fn describe_with(&self, show: impl Fn(&str) -> String) -> String {
        match self {
            Self::Contains(v) => format!("contains “{v}”"),
            Self::NotContains(v) => format!("doesn't contain “{v}”"),
            Self::Equals(v) => format!("= {}", show(v)),
            Self::NotEquals(v) => format!("≠ {}", show(v)),
            Self::GreaterThan(v) => format!("> {}", show(v)),
            Self::LessThan(v) => format!("< {}", show(v)),
            Self::Between(a, b) => format!("between {} and {}", show(a), show(b)),
            Self::OneOf(values) if values.len() == 1 => format!("= {}", show(&values[0])),
            Self::OneOf(values) => {
                let listed: Vec<String> = values.iter().take(3).map(|v| show(v)).collect();
                let more = values.len().saturating_sub(3);
                let more = if more > 0 {
                    format!(" +{more}")
                } else {
                    String::new()
                };
                format!("is {}{more}", listed.join(", "))
            }
            Self::IsNull => "is empty".into(),
            Self::IsNotNull => "is not empty".into(),
        }
    }
}

impl ViewSpec {
    pub fn is_empty(&self) -> bool {
        self.sort.is_empty() && self.filters.is_empty() && self.search.trim().is_empty()
    }

    /// `WHERE … ORDER BY …` for this spec, or an empty string.
    pub fn clauses(&self, columns: &[Column]) -> String {
        let mut conditions: Vec<String> = self
            .filters
            .iter()
            .filter_map(|f| {
                let column = columns.iter().find(|c| c.name == f.column)?;
                Some(condition(column, &f.op))
            })
            .collect();

        let search = self.search.trim();
        if !search.is_empty() && !columns.is_empty() {
            let haystack = columns
                .iter()
                .map(|c| format!("coalesce(CAST({} AS VARCHAR), '')", quote_ident(&c.name)))
                .collect::<Vec<_>>()
                .join(" || chr(31) || ");
            conditions.push(format!(
                "contains(lower({haystack}), lower({}))",
                quote_str(search)
            ));
        }

        let mut sql = String::new();
        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }
        let order: Vec<String> = self
            .sort
            .iter()
            .filter(|k| columns.iter().any(|c| c.name == k.column))
            .map(|k| {
                let dir = if k.descending { "DESC" } else { "ASC" };
                format!("{} {dir} NULLS LAST", quote_ident(&k.column))
            })
            .collect();
        if !order.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(&order.join(", "));
        }
        sql
    }
}

fn condition(column: &Column, op: &FilterOp) -> String {
    // A VARIANT compares by its text, as the grid shows it: a typed-in value
    // cast to VARIANT holds text, so it would never equal a number held in one.
    let variant = column.sql_type == "VARIANT";
    let col = if variant {
        format!("CAST({} AS VARCHAR)", quote_ident(&column.name))
    } else {
        quote_ident(&column.name)
    };
    let text = format!("lower(CAST({col} AS VARCHAR))");
    // Text columns compare as text; others cast the value to the column
    // type. Values keep their spaces, which an ENUM or BLOB value can
    // hold; the column menu trims what's typed into it instead.
    let typed = |v: &str| {
        if variant || column.kind == ColumnKind::Text {
            quote_str(v)
        } else {
            format!("TRY_CAST({} AS {})", quote_str(v), column.sql_type)
        }
    };
    match op {
        FilterOp::Contains(v) => format!("contains({text}, lower({}))", quote_str(v)),
        FilterOp::NotContains(v) => {
            format!(
                "({col} IS NULL OR NOT contains({text}, lower({})))",
                quote_str(v)
            )
        }
        FilterOp::Equals(v) => format!("{col} = {}", typed(v)),
        FilterOp::NotEquals(v) => format!("{col} IS DISTINCT FROM {}", typed(v)),
        FilterOp::GreaterThan(v) => format!("{col} > {}", typed(v)),
        FilterOp::LessThan(v) => format!("{col} < {}", typed(v)),
        FilterOp::Between(a, b) => format!("{col} BETWEEN {} AND {}", typed(a), typed(b)),
        FilterOp::OneOf(values) if values.is_empty() => "false".into(),
        // Matches as `=` does, so `10` and a picked `10.0` are one number.
        FilterOp::OneOf(values) => format!(
            "{col} IN ({})",
            values
                .iter()
                .map(|v| typed(v))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        FilterOp::IsNull => format!("{col} IS NULL"),
        FilterOp::IsNotNull => format!("{col} IS NOT NULL"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes() {
        assert_eq!(quote_ident(r#"a"b"#), r#""a""b""#);
        assert_eq!(quote_str("it's"), "'it''s'");
    }

    #[test]
    fn builds_clauses() {
        let columns = vec![Column::new("n", "BIGINT"), Column::new("s", "VARCHAR")];
        let spec = ViewSpec {
            sort: vec![SortKey {
                column: "n".into(),
                descending: true,
            }],
            filters: vec![Filter {
                column: "n".into(),
                op: FilterOp::GreaterThan("10".into()),
            }],
            search: String::new(),
        };
        assert_eq!(
            spec.clauses(&columns),
            r#" WHERE "n" > TRY_CAST('10' AS BIGINT) ORDER BY "n" DESC NULLS LAST"#
        );
        assert_eq!(ViewSpec::default().clauses(&columns), "");
    }

    #[test]
    fn one_of_matches_values_as_equals_does() {
        let columns = vec![Column::new("n", "DOUBLE"), Column::new("s", "VARCHAR")];
        let spec = |column: &str, values: &[&str]| ViewSpec {
            filters: vec![Filter {
                column: column.into(),
                op: FilterOp::OneOf(values.iter().map(|v| v.to_string()).collect()),
            }],
            ..Default::default()
        };
        assert_eq!(
            spec("s", &["a", "it's"]).clauses(&columns),
            r#" WHERE "s" IN ('a', 'it''s')"#
        );
        assert_eq!(
            spec("n", &["10", "20.0"]).clauses(&columns),
            r#" WHERE "n" IN (TRY_CAST('10' AS DOUBLE), TRY_CAST('20.0' AS DOUBLE))"#
        );
        // Nothing picked lets nothing through.
        assert_eq!(spec("s", &[]).clauses(&columns), " WHERE false");
    }

    /// A picked value's spaces are part of it: `' a'` is its own ENUM member.
    #[test]
    fn picked_values_keep_their_spaces() {
        let columns = vec![Column::new("e", "ENUM('a', ' a')")];
        let spec = ViewSpec {
            filters: vec![Filter {
                column: "e".into(),
                op: FilterOp::OneOf(vec![" a".into()]),
            }],
            ..Default::default()
        };
        assert_eq!(
            spec.clauses(&columns),
            r#" WHERE "e" IN (TRY_CAST(' a' AS ENUM('a', ' a')))"#
        );
    }

    #[test]
    fn describes_filters() {
        let one_of =
            |values: &[&str]| FilterOp::OneOf(values.iter().map(|v| v.to_string()).collect());
        assert_eq!(one_of(&["a"]).describe(), "= a");
        assert_eq!(one_of(&["a", "b"]).describe(), "is a, b");
        assert_eq!(one_of(&["a", "b", "c"]).describe(), "is a, b, c");
        assert_eq!(
            one_of(&["a", "b", "c", "d", "e"]).describe(),
            "is a, b, c +2"
        );
        assert_eq!(FilterOp::GreaterThan("10".into()).describe(), "> 10");
        assert_eq!(
            FilterOp::Between("1".into(), "2".into()).describe_with(|v| format!("{v}%")),
            "between 1% and 2%"
        );
        // Searched-for text is shown as typed.
        assert_eq!(
            FilterOp::Contains("1".into()).describe_with(|v| format!("{v}%")),
            "contains “1”"
        );
    }
}
