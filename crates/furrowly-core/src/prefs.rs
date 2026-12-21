//! Ranking preferences: domain rules, topic weights and result re-ranking.

use std::collections::HashMap;
use std::str::FromStr;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::merge::{RRF_K, SearchResult};
use crate::store::{ParseEnumError, Store, StoreError};
use crate::urlpolicy::host_in_domain;

/// How a matching domain rule changes a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Boost,
    Lower,
    Block,
}

impl RuleAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Boost => "boost",
            Self::Lower => "lower",
            Self::Block => "block",
        }
    }
}

impl FromStr for RuleAction {
    type Err = ParseEnumError;

    fn from_str(text: &str) -> Result<Self, ParseEnumError> {
        match text {
            "boost" => Ok(Self::Boost),
            "lower" => Ok(Self::Lower),
            "block" => Ok(Self::Block),
            other => Err(ParseEnumError(other.to_owned())),
        }
    }
}

impl ToSql for RuleAction {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

impl FromSql for RuleAction {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error| FromSqlError::Other(Box::new(error)))
    }
}

/// A domain rule as loaded from the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainRule {
    pub domain: String,
    pub action: RuleAction,
}

/// A topic whose terms boost matching results by `weight`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Topic {
    pub name: String,
    pub terms: Vec<String>,
    pub weight: f64,
}

/// All ranking preferences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prefs {
    pub rules: Vec<DomainRule>,
    pub topics: Vec<Topic>,
    pub personalize: bool,
    #[serde(default)]
    pub excluded: Vec<String>,
}

impl Prefs {
    /// The longest rule whose domain contains `host`.
    pub fn rule_for(&self, host: &str) -> Option<RuleAction> {
        self.rules
            .iter()
            .filter(|rule| host_in_domain(host, &rule.domain))
            .max_by_key(|rule| rule.domain.len())
            .map(|rule| rule.action)
    }

    /// True if the host is blocked by a rule or excluded.
    pub fn is_blocked(&self, host: &str) -> bool {
        self.rule_for(host) == Some(RuleAction::Block) || self.is_excluded(host)
    }

    /// True if some host can be hidden: there is an exclusion or a Block rule.
    pub fn hides_anything(&self) -> bool {
        !self.excluded.is_empty() || self.rules.iter().any(|r| r.action == RuleAction::Block)
    }

    pub fn is_excluded(&self, host: &str) -> bool {
        self.excluded
            .iter()
            .any(|domain| host_in_domain(host, domain))
    }

    pub fn is_excluded_url(&self, url: &url::Url) -> bool {
        url.host_str().is_some_and(|host| self.is_excluded(host))
    }

    pub fn domain_multiplier(&self, host: &str) -> f64 {
        match self.rule_for(host) {
            Some(RuleAction::Boost) => 2.0,
            Some(RuleAction::Lower) => 0.5,
            Some(RuleAction::Block) => 0.0,
            None => 1.0,
        }
    }

    /// Product of the weights of topics with a term found in `text`, clamped.
    pub fn topic_multiplier(&self, text: &str) -> f64 {
        if !self.personalize {
            return 1.0;
        }
        let text = text.to_lowercase();
        self.topics
            .iter()
            .filter(|topic| {
                topic
                    .terms
                    .iter()
                    .any(|term| !term.is_empty() && text.contains(&term.to_lowercase()))
            })
            .map(|topic| clamp_weight(topic.weight))
            .product::<f64>()
            .clamp(0.25, 4.0)
    }
}

/// Weights live in `[0.0, 3.0]`; NaN is stored as zero so SQLite keeps a number.
fn clamp_weight(weight: f64) -> f64 {
    if weight.is_nan() {
        0.0
    } else {
        weight.clamp(0.0, 3.0)
    }
}

impl Store {
    pub fn add_excluded_domain(&mut self, domain: &str, now: i64) -> Result<String, StoreError> {
        let domain = crate::urlpolicy::normalize_domain(domain)
            .ok_or_else(|| StoreError::Invalid("invalid domain".into()))?;
        self.conn().execute(
            "INSERT OR IGNORE INTO excluded_domains (domain, created_at) VALUES (?1, ?2)",
            params![domain, now],
        )?;
        Ok(domain)
    }

    pub fn remove_excluded_domain(&mut self, domain: &str) -> Result<bool, StoreError> {
        let domain = crate::urlpolicy::normalize_domain(domain)
            .ok_or_else(|| StoreError::Invalid("invalid domain".into()))?;
        Ok(self
            .conn()
            .execute("DELETE FROM excluded_domains WHERE domain = ?1", [domain])?
            > 0)
    }

    pub fn list_excluded_domains(&self) -> Result<Vec<String>, StoreError> {
        let mut stmt = self
            .conn()
            .prepare("SELECT domain FROM excluded_domains ORDER BY domain")?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn set_rule(&mut self, domain: &str, action: RuleAction) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR REPLACE INTO domain_rules (domain, action) VALUES (?1, ?2)",
            params![domain, action],
        )?;
        Ok(())
    }

    pub fn remove_rule(&mut self, domain: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .execute("DELETE FROM domain_rules WHERE domain = ?1", [domain])?
            > 0)
    }

    pub fn set_topic(&mut self, topic: &Topic) -> Result<(), StoreError> {
        let terms = serde_json::to_string(&topic.terms)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        self.conn().execute(
            "INSERT OR REPLACE INTO topics (name, terms, weight) VALUES (?1, ?2, ?3)",
            params![topic.name, terms, clamp_weight(topic.weight)],
        )?;
        Ok(())
    }

    pub fn remove_topic(&mut self, name: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .execute("DELETE FROM topics WHERE name = ?1", [name])?
            > 0)
    }

    pub fn load_prefs(&self, personalize: bool) -> Result<Prefs, StoreError> {
        let rules = {
            let mut stmt = self
                .conn()
                .prepare("SELECT domain, action FROM domain_rules ORDER BY domain")?;
            stmt.query_map([], |row| {
                Ok(DomainRule {
                    domain: row.get(0)?,
                    action: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        let topics = {
            let mut stmt = self
                .conn()
                .prepare("SELECT name, terms, weight FROM topics ORDER BY name")?;
            stmt.query_map([], |row| {
                let terms: String = row.get(1)?;
                Ok(Topic {
                    name: row.get(0)?,
                    terms: serde_json::from_str(&terms).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    weight: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        Ok(Prefs {
            rules,
            topics,
            personalize,
            excluded: self.list_excluded_domains()?,
        })
    }

    /// Clears topics and access history; domain rules stay.
    pub fn reset_prefs(&mut self) -> Result<(), StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM topics", [])?;
        tx.execute("UPDATE documents SET access_count = 0", [])?;
        tx.commit()?;
        Ok(())
    }
}

/// 1.0 up to 30 days, falling linearly to 0.8 at 365 days.
pub fn freshness(fetched_at: Option<i64>, now: i64) -> f64 {
    const DAY_SECS: f64 = 86_400.0;
    let Some(fetched_at) = fetched_at else {
        return 1.0;
    };
    let days = now.saturating_sub(fetched_at) as f64 / DAY_SECS;
    if days <= 30.0 {
        1.0
    } else if days >= 365.0 {
        0.8
    } else {
        1.0 - 0.2 * (days - 30.0) / 335.0
    }
}

/// Drops blocked hosts, scores by input rank and preferences, then diversifies.
#[allow(dead_code)] // Used by prefs unit tests.
pub fn apply_ranking(
    results: Vec<SearchResult>,
    prefs: &Prefs,
    now: i64,
    limit: usize,
) -> Vec<SearchResult> {
    apply_ranking_boosted(results, prefs, now, limit, &|_| 1.0)
}

/// [`apply_ranking`] with an extra per-result multiplier (search filter boosts), clamped to
/// the topic range.
pub fn apply_ranking_boosted(
    results: Vec<SearchResult>,
    prefs: &Prefs,
    now: i64,
    limit: usize,
    boost: &dyn Fn(&SearchResult) -> f64,
) -> Vec<SearchResult> {
    let mut scored = Vec::with_capacity(results.len());
    for (index, result) in results.into_iter().enumerate() {
        if prefs.is_blocked(host_of(&result)) {
            continue;
        }
        let text = format!("{} {} {}", result.title, result.snippet, result.url);
        let score = 1.0 / (RRF_K + index as f64 + 1.0)
            * prefs.domain_multiplier(host_of(&result))
            * prefs.topic_multiplier(&text)
            * freshness(result.fetched_at, now)
            * boost(&result).clamp(0.25, 4.0);
        scored.push((score, result));
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut ranked: Vec<SearchResult> = scored.into_iter().map(|(_, result)| result).collect();
    diversify(&mut ranked);
    ranked.truncate(limit);
    ranked
}

fn host_of(result: &SearchResult) -> &str {
    result.url.host_str().unwrap_or_default()
}

/// Caps a host at three results inside the top ten, moving the rest after them.
fn diversify(ranked: &mut Vec<SearchResult>) {
    let top = ranked.len().min(10);
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut kept = Vec::with_capacity(ranked.len());
    let mut moved = Vec::new();
    for (index, result) in std::mem::take(ranked).into_iter().enumerate() {
        let count = seen.entry(host_of(&result).to_owned()).or_insert(0);
        *count += 1;
        if index < top && *count > 3 {
            moved.push(result);
        } else {
            kept.push(result);
        }
    }

    let insert_at = top.saturating_sub(moved.len());
    let mut ordered = Vec::with_capacity(kept.len() + moved.len());
    let mut kept = kept.into_iter();
    ordered.extend(kept.by_ref().take(insert_at));
    ordered.extend(moved);
    ordered.extend(kept);
    *ranked = ordered;
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::merge::Origin;
    use crate::store::{DocSource, NewDocument};
    use crate::urlnorm::Url;

    fn result(url: &str, title: &str) -> SearchResult {
        SearchResult {
            url: Url::parse(url).unwrap(),
            title: title.to_owned(),
            snippet: format!("{title} snippet"),
            origin: Origin::Local,
            fetched_at: None,
            published_at: None,
            vote: None,
        }
    }

    fn urls(results: &[SearchResult]) -> Vec<&str> {
        results.iter().map(|result| result.url.as_str()).collect()
    }

    fn with_rules(rules: &[(&str, RuleAction)]) -> Prefs {
        Prefs {
            rules: rules
                .iter()
                .map(|(domain, action)| DomainRule {
                    domain: (*domain).to_owned(),
                    action: *action,
                })
                .collect(),
            topics: Vec::new(),
            personalize: true,
            excluded: vec![],
        }
    }

    #[test]
    fn block_removes_results() {
        let results = vec![
            result("https://a.com/1", "A"),
            result("https://b.com/1", "B"),
            result("https://news.b.com/2", "B news"),
        ];

        let ranked = apply_ranking(results, &with_rules(&[("b.com", RuleAction::Block)]), 0, 10);

        assert_eq!(urls(&ranked), ["https://a.com/1"]);
    }

    #[test]
    fn boost_and_lower_reorder() {
        let results = vec![
            result("https://a.com/1", "A"),
            result("https://b.com/1", "B"),
            result("https://c.com/1", "C"),
        ];
        let prefs = with_rules(&[("a.com", RuleAction::Lower), ("c.com", RuleAction::Boost)]);

        let ranked = apply_ranking(results, &prefs, 0, 10);

        assert_eq!(
            urls(&ranked),
            ["https://c.com/1", "https://b.com/1", "https://a.com/1"]
        );
    }

    #[test]
    fn longest_rule_wins() {
        let prefs = with_rules(&[
            ("example.com", RuleAction::Lower),
            ("docs.example.com", RuleAction::Boost),
        ]);

        assert_eq!(prefs.rule_for("docs.example.com"), Some(RuleAction::Boost));
        assert_eq!(prefs.rule_for("www.example.com"), Some(RuleAction::Lower));
        assert_eq!(prefs.rule_for("example.org"), None);
        assert!((prefs.domain_multiplier("docs.example.com") - 2.0).abs() < 1e-9);
        assert!((prefs.domain_multiplier("www.example.com") - 0.5).abs() < 1e-9);
    }

    #[test]
    fn topic_weight_and_personalize_off() {
        let results = || {
            vec![
                result("https://b.com/cooking", "Cooking"),
                result("https://a.com/rust", "Rust guide"),
            ]
        };
        let rust = Topic {
            name: "rust".to_owned(),
            terms: vec!["rust".to_owned()],
            weight: 2.0,
        };

        let personalized = Prefs {
            rules: Vec::new(),
            topics: vec![rust.clone()],
            personalize: true,
            excluded: vec![],
        };
        assert_eq!(
            urls(&apply_ranking(results(), &personalized, 0, 10)),
            ["https://a.com/rust", "https://b.com/cooking"]
        );

        let plain = Prefs {
            rules: Vec::new(),
            topics: vec![rust.clone()],
            personalize: false,
            excluded: vec![],
        };
        assert_eq!(
            urls(&apply_ranking(results(), &plain, 0, 10)),
            ["https://b.com/cooking", "https://a.com/rust"]
        );

        let clamped = Prefs {
            rules: Vec::new(),
            topics: vec![
                Topic {
                    name: "rust".to_owned(),
                    terms: vec!["rust".to_owned()],
                    weight: 9.0,
                },
                Topic {
                    name: "cargo".to_owned(),
                    terms: vec!["cargo".to_owned()],
                    weight: 9.0,
                },
            ],
            personalize: true,
            excluded: vec![],
        };
        assert!((clamped.topic_multiplier("rust and cargo") - 4.0).abs() < 1e-9);
        assert!((clamped.topic_multiplier("nothing") - 1.0).abs() < 1e-9);

        let zero = Prefs {
            rules: Vec::new(),
            topics: vec![Topic {
                name: "spam".to_owned(),
                terms: vec!["spam".to_owned()],
                weight: 0.0,
            }],
            personalize: true,
            excluded: vec![],
        };
        assert!((zero.topic_multiplier("spam") - 0.25).abs() < 1e-9);
    }

    #[test]
    fn freshness_values() {
        let now = 1_000_000_000;
        let days = |days: f64| now - (days * 86_400.0) as i64;

        assert!((freshness(None, now) - 1.0).abs() < 1e-9);
        assert!((freshness(Some(days(0.0)), now) - 1.0).abs() < 1e-9);
        assert!((freshness(Some(days(30.0)), now) - 1.0).abs() < 1e-9);
        assert!((freshness(Some(days(197.5)), now) - 0.9).abs() < 1e-9);
        assert!((freshness(Some(days(365.0)), now) - 0.8).abs() < 1e-9);
        assert!((freshness(Some(days(900.0)), now) - 0.8).abs() < 1e-9);
    }

    #[test]
    fn diversity_three_per_host() {
        let mut results = Vec::new();
        for n in 1..=6 {
            results.push(result(&format!("https://x.com/{n}"), &format!("x{n}")));
        }
        for n in 1..=4 {
            results.push(result(&format!("https://y{n}.com/"), &format!("y{n}")));
        }

        let prefs = Prefs {
            rules: Vec::new(),
            topics: Vec::new(),
            personalize: false,
            excluded: vec![],
        };
        let ranked = apply_ranking(results, &prefs, 0, 10);

        assert_eq!(
            urls(&ranked),
            [
                "https://x.com/1",
                "https://x.com/2",
                "https://x.com/3",
                "https://y1.com/",
                "https://y2.com/",
                "https://y3.com/",
                "https://y4.com/",
                "https://x.com/4",
                "https://x.com/5",
                "https://x.com/6",
            ]
        );
    }

    #[test]
    fn prefs_persist_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let doc_url = Url::parse("https://example.com/page").unwrap();

        {
            let mut store = Store::open(&path).unwrap();
            let doc = NewDocument {
                url: doc_url.clone(),
                title: "Example".to_owned(),
                markdown: "alpha".to_owned(),
                text: "alpha".to_owned(),
                passages: vec!["alpha".to_owned()],
                fetched_at: 100,
                source: DocSource::Explicit,
            };
            let doc_id = store.upsert(&doc).unwrap();
            store.touch(doc_id).unwrap();
            store.set_rule("example.com", RuleAction::Lower).unwrap();
            store
                .set_rule("ads.example.org", RuleAction::Block)
                .unwrap();
            store
                .set_topic(&Topic {
                    name: "rust".to_owned(),
                    terms: vec!["rust".to_owned(), "cargo".to_owned()],
                    weight: 9.0,
                })
                .unwrap();
            store
                .set_topic(&Topic {
                    name: "cooking".to_owned(),
                    terms: vec!["recipe".to_owned()],
                    weight: -1.0,
                })
                .unwrap();
            assert!(!store.remove_rule("missing.test").unwrap());
        }

        let mut store = Store::open(&path).unwrap();
        let loaded = store.load_prefs(true).unwrap();

        assert!(loaded.personalize);
        assert_eq!(
            loaded.rules,
            vec![
                DomainRule {
                    domain: "ads.example.org".to_owned(),
                    action: RuleAction::Block,
                },
                DomainRule {
                    domain: "example.com".to_owned(),
                    action: RuleAction::Lower,
                },
            ]
        );
        assert_eq!(loaded.topics.len(), 2);
        assert_eq!(loaded.topics[0].name, "cooking");
        assert_eq!(loaded.topics[0].terms, ["recipe"]);
        assert!((loaded.topics[0].weight - 0.0).abs() < 1e-9);
        assert_eq!(loaded.topics[1].name, "rust");
        assert_eq!(loaded.topics[1].terms, ["rust", "cargo"]);
        assert!((loaded.topics[1].weight - 3.0).abs() < 1e-9);

        assert_eq!(store.doc_by_url(&doc_url).unwrap().unwrap().access_count, 1);

        assert!(store.remove_rule("example.com").unwrap());
        assert!(!store.remove_rule("example.com").unwrap());
        assert!(store.remove_topic("rust").unwrap());
        assert!(!store.remove_topic("rust").unwrap());

        store.reset_prefs().unwrap();

        let after = store.load_prefs(true).unwrap();
        assert_eq!(
            after.rules,
            vec![DomainRule {
                domain: "ads.example.org".to_owned(),
                action: RuleAction::Block,
            }]
        );
        assert!(after.topics.is_empty());
        assert_eq!(store.doc_by_url(&doc_url).unwrap().unwrap().access_count, 0);
    }
}
