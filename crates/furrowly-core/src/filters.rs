//! Provider-agnostic search filters: domains, dates, language, country, category.

use chrono::{DateTime, Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::provider::WebResult;
use crate::provider::specialist::SourceName;

/// Tavily's limits, used for every provider.
const MAX_INCLUDE_DOMAINS: usize = 300;
const MAX_EXCLUDE_DOMAINS: usize = 150;
const MAX_RECENCY_DAYS: u32 = 3_650;

/// The 40 most widely spoken languages, English name to ISO 639-1.
const LANGUAGE_NAMES: &[(&str, &str)] = &[
    ("arabic", "ar"),
    ("bengali", "bn"),
    ("chinese", "zh"),
    ("czech", "cs"),
    ("danish", "da"),
    ("dutch", "nl"),
    ("english", "en"),
    ("finnish", "fi"),
    ("french", "fr"),
    ("german", "de"),
    ("greek", "el"),
    ("hebrew", "he"),
    ("hindi", "hi"),
    ("hungarian", "hu"),
    ("indonesian", "id"),
    ("italian", "it"),
    ("japanese", "ja"),
    ("javanese", "jv"),
    ("korean", "ko"),
    ("malay", "ms"),
    ("mandarin", "zh"),
    ("marathi", "mr"),
    ("norwegian", "no"),
    ("persian", "fa"),
    ("polish", "pl"),
    ("portuguese", "pt"),
    ("punjabi", "pa"),
    ("romanian", "ro"),
    ("russian", "ru"),
    ("spanish", "es"),
    ("swahili", "sw"),
    ("swedish", "sv"),
    ("tagalog", "tl"),
    ("tamil", "ta"),
    ("telugu", "te"),
    ("thai", "th"),
    ("turkish", "tr"),
    ("ukrainian", "uk"),
    ("urdu", "ur"),
    ("vietnamese", "vi"),
];

/// Every ISO 639-1 code, space separated (the language subtag of a tag).
const ISO_639_1: &str = "\
    aa ab ae af ak am an ar as av ay az
    ba be bg bh bi bm bn bo br bs
    ca ce ch co cr cs cu cv cy
    da de dv dz
    ee el en eo es et eu
    fa ff fi fj fo fr fy
    ga gd gl gn gu gv
    ha he hi ho hr ht hu hy hz
    ia id ie ig ii ik io is it iu
    ja jv
    ka kg ki kj kk kl km kn ko kr ks ku kv kw ky
    la lb lg li ln lo lt lu lv
    mg mh mi mk ml mn mr ms mt my
    na nb nd ne ng nl nn no nr nv ny
    oc oj om or os
    pa pi pl ps pt
    qu
    rm rn ro ru rw
    sa sc sd se sg si sk sl sm sn so sq sr ss st su sv sw
    ta te tg th ti tk tl tn to tr ts tt tw ty
    ug uk ur uz
    ve vi vo
    wa wo
    xh
    yi yo
    za zh zu
    ";

/// Countries Tavily accepts, ISO 3166-1 alpha-2 to its lowercase English name.
const COUNTRIES: &str = "AD:andorra,AE:united arab emirates,AF:afghanistan,\
    AG:antigua and barbuda,AL:albania,AM:armenia,AO:angola,AR:argentina,AT:austria,\
    AU:australia,AZ:azerbaijan,BA:bosnia and herzegovina,BB:barbados,BD:bangladesh,\
    BE:belgium,BF:burkina faso,BG:bulgaria,BH:bahrain,BI:burundi,BJ:benin,BN:brunei,\
    BO:bolivia,BR:brazil,BS:bahamas,BT:bhutan,BW:botswana,BY:belarus,BZ:belize,\
    CA:canada,CD:democratic republic of the congo,CF:central african republic,\
    CG:republic of the congo,CH:switzerland,CI:ivory coast,CL:chile,CM:cameroon,\
    CN:china,CO:colombia,CR:costa rica,CU:cuba,CV:cape verde,CY:cyprus,CZ:czechia,\
    DE:germany,DJ:djibouti,DK:denmark,DM:dominica,DO:dominican republic,DZ:algeria,\
    EC:ecuador,EE:estonia,EG:egypt,ER:eritrea,ES:spain,ET:ethiopia,FI:finland,\
    FJ:fiji,FM:micronesia,FR:france,GA:gabon,GB:united kingdom,GD:grenada,\
    GE:georgia,GH:ghana,GM:gambia,GN:guinea,GQ:equatorial guinea,GR:greece,\
    GT:guatemala,GW:guinea-bissau,GY:guyana,HN:honduras,HR:croatia,HT:haiti,\
    HU:hungary,ID:indonesia,IE:ireland,IL:israel,IN:india,IQ:iraq,IR:iran,\
    IS:iceland,IT:italy,JM:jamaica,JO:jordan,JP:japan,KE:kenya,KG:kyrgyzstan,\
    KH:cambodia,KI:kiribati,KM:comoros,KN:saint kitts and nevis,KP:north korea,\
    KR:south korea,KW:kuwait,KZ:kazakhstan,LA:laos,LB:lebanon,LC:saint lucia,\
    LI:liechtenstein,LK:sri lanka,LR:liberia,LS:lesotho,LT:lithuania,\
    LU:luxembourg,LV:latvia,LY:libya,MA:morocco,MC:monaco,MD:moldova,\
    ME:montenegro,MG:madagascar,MH:marshall islands,MK:north macedonia,ML:mali,\
    MM:myanmar,MN:mongolia,MR:mauritania,MT:malta,MU:mauritius,MV:maldives,\
    MW:malawi,MX:mexico,MY:malaysia,MZ:mozambique,NA:namibia,NE:niger,NG:nigeria,\
    NI:nicaragua,NL:netherlands,NO:norway,NP:nepal,NR:nauru,NZ:new zealand,\
    OM:oman,PA:panama,PE:peru,PG:papua new guinea,PH:philippines,PK:pakistan,\
    PL:poland,PS:palestine,PT:portugal,PW:palau,PY:paraguay,QA:qatar,RO:romania,\
    RS:serbia,RU:russia,RW:rwanda,SA:saudi arabia,SB:solomon islands,\
    SC:seychelles,SD:sudan,SE:sweden,SG:singapore,SI:slovenia,SK:slovakia,\
    SL:sierra leone,SM:san marino,SN:senegal,SO:somalia,SR:suriname,\
    SS:south sudan,ST:sao tome and principe,SV:el salvador,SY:syria,SZ:eswatini,\
    TD:chad,TG:togo,TH:thailand,TJ:tajikistan,TL:timor-leste,TM:turkmenistan,\
    TN:tunisia,TO:tonga,TR:turkey,TT:trinidad and tobago,TV:tuvalu,TW:taiwan,\
    TZ:tanzania,UA:ukraine,UG:uganda,US:united states,UY:uruguay,UZ:uzbekistan,\
    VA:vatican city,VC:saint vincent and the grenadines,VE:venezuela,VN:vietnam,\
    VU:vanuatu,WS:samoa,YE:yemen,ZA:south africa,ZM:zambia,ZW:zimbabwe";

const PAPERS_DOMAINS: &[&str] = &[
    "arxiv.org",
    "doi.org",
    "semanticscholar.org",
    "openalex.org",
    "acm.org",
    "ieee.org",
    "nature.com",
    "springer.com",
    "sciencedirect.com",
    "ncbi.nlm.nih.gov",
    "biorxiv.org",
    "ssrn.com",
];

const CODE_DOMAINS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "codeberg.org",
    "stackoverflow.com",
    "docs.rs",
    "crates.io",
    "npmjs.com",
    "pypi.org",
    "pkg.go.dev",
    "readthedocs.io",
    "developer.mozilla.org",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    General,
    News,
    Papers,
    Code,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchFilters {
    pub include_domains: Vec<String>,
    pub exclude_domains: Vec<String>,
    pub recency_days: Option<u32>,
    pub date_from: Option<NaiveDate>,
    pub date_to: Option<NaiveDate>,
    pub language: Option<String>,
    pub country: Option<String>,
    pub category: Option<Category>,
    /// Specialist sources named by the caller (at most 6, deduped by `normalized`).
    #[serde(default)]
    pub sources: Vec<SourceName>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    IncludeDomains,
    ExcludeDomains,
    Recency,
    DateRange,
    Language,
    Country,
    Category,
}

impl FilterKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::IncludeDomains => "domain",
            Self::ExcludeDomains => "exclude-domain",
            Self::Recency => "recency",
            Self::DateRange => "date range",
            Self::Language => "language",
            Self::Country => "country",
            Self::Category => "category",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FilterError {
    #[error("too many domain filters (max 300 include, 150 exclude)")]
    TooManyDomains,
    #[error("invalid domain: {0}")]
    BadDomain(String),
    #[error("recency must be 1-3650 days")]
    BadRecency,
    #[error("recency and a date range are mutually exclusive")]
    RecencyAndRange,
    #[error("date range start is after its end")]
    BadRange,
    #[error("unsupported language: {0}")]
    BadLanguage(String),
    #[error("unsupported country: {0}")]
    BadCountry(String),
}

impl SearchFilters {
    /// Lowercases and normalizes domains, validates limits and dates, and maps
    /// language/country to the codes providers expect.
    pub fn normalized(self) -> Result<SearchFilters, FilterError> {
        let include_domains = normalize_domains(self.include_domains, MAX_INCLUDE_DOMAINS)?;
        let exclude_domains = normalize_domains(self.exclude_domains, MAX_EXCLUDE_DOMAINS)?;
        if let Some(days) = self.recency_days
            && !(1..=MAX_RECENCY_DAYS).contains(&days)
        {
            return Err(FilterError::BadRecency);
        }
        if self.recency_days.is_some() && (self.date_from.is_some() || self.date_to.is_some()) {
            return Err(FilterError::RecencyAndRange);
        }
        if let (Some(from), Some(to)) = (self.date_from, self.date_to)
            && from > to
        {
            return Err(FilterError::BadRange);
        }
        Ok(SearchFilters {
            include_domains,
            exclude_domains,
            recency_days: self.recency_days,
            date_from: self.date_from,
            date_to: self.date_to,
            language: self
                .language
                .as_deref()
                .map(normalize_language)
                .transpose()?,
            country: self.country.as_deref().map(normalize_country).transpose()?,
            category: self.category,
            sources: dedupe_sources(self.sources),
        })
    }
}

fn dedupe_sources(raw: Vec<SourceName>) -> Vec<SourceName> {
    let mut sources: Vec<SourceName> = Vec::new();
    for source in raw {
        if !sources.contains(&source) {
            sources.push(source);
        }
    }
    sources
}

fn normalize_domains(raw: Vec<String>, limit: usize) -> Result<Vec<String>, FilterError> {
    let mut domains: Vec<String> = Vec::new();
    for domain in raw {
        let domain = normalize_domain(&domain)?;
        if !domains.contains(&domain) {
            domains.push(domain);
        }
    }
    if domains.len() > limit {
        return Err(FilterError::TooManyDomains);
    }
    Ok(domains)
}

fn normalize_domain(raw: &str) -> Result<String, FilterError> {
    let input = raw.trim().trim_start_matches("*.");
    let candidate = if input.contains("://") {
        input.to_owned()
    } else {
        format!("http://{input}")
    };
    let host = Url::parse(&candidate)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .ok_or_else(|| FilterError::BadDomain(raw.to_owned()))?;
    let host = host
        .trim_end_matches('.')
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let valid = host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..")
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if valid {
        Ok(host)
    } else {
        Err(FilterError::BadDomain(raw.to_owned()))
    }
}

fn normalize_language(raw: &str) -> Result<String, FilterError> {
    let value = raw.trim().to_ascii_lowercase();
    if let Some((_, code)) = LANGUAGE_NAMES.iter().find(|(name, _)| *name == value) {
        return Ok((*code).to_owned());
    }
    let mut parts = value.split('-');
    let language = parts.next().unwrap_or_default();
    let region = parts.next();
    let valid_region = region.is_none_or(|region| {
        (2..=4).contains(&region.len()) && region.chars().all(|c| c.is_ascii_alphanumeric())
    });
    if parts.next().is_some() || !is_iso_639_1(language) || !valid_region {
        return Err(FilterError::BadLanguage(raw.to_owned()));
    }
    Ok(language.to_owned())
}

fn is_iso_639_1(code: &str) -> bool {
    ISO_639_1
        .split_ascii_whitespace()
        .any(|known| known == code)
}

fn country_pairs() -> impl Iterator<Item = (&'static str, &'static str)> {
    COUNTRIES
        .split(',')
        .filter_map(|entry| entry.split_once(':'))
}

fn normalize_country(raw: &str) -> Result<String, FilterError> {
    let value = raw.trim();
    if let Some((code, _)) = country_pairs()
        .find(|(code, name)| code.eq_ignore_ascii_case(value) || name.eq_ignore_ascii_case(value))
    {
        return Ok(code.to_owned());
    }
    Err(FilterError::BadCountry(raw.to_owned()))
}

/// Reverse lookup for Tavily's lowercase country names.
pub fn tavily_country_name(cc: &str) -> Option<&'static str> {
    let value = cc.trim();
    country_pairs()
        .find(|(code, _)| code.eq_ignore_ascii_case(value))
        .map(|(_, name)| name)
}

/// True when `host` is `domain` or a subdomain of it (`badexample.com` does not match).
pub fn host_matches(host: &str, domain: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let domain = domain
        .trim()
        .trim_start_matches("*.")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    !domain.is_empty()
        && (host == domain
            || host
                .strip_suffix(domain.as_str())
                .is_some_and(|prefix| prefix.ends_with('.')))
}

/// Drops results whose known domain or date contradicts the filter; unknown dates pass.
pub fn post_filter_web(
    results: Vec<WebResult>,
    filters: &SearchFilters,
    today: NaiveDate,
) -> Vec<WebResult> {
    let cutoff = filters
        .recency_days
        .map(|days| today - Duration::days(i64::from(days)));
    results
        .into_iter()
        .filter(|result| {
            let host = result.url.host_str().unwrap_or_default();
            if !filters.include_domains.is_empty()
                && !filters
                    .include_domains
                    .iter()
                    .any(|domain| host_matches(host, domain))
            {
                return false;
            }
            if filters
                .exclude_domains
                .iter()
                .any(|domain| host_matches(host, domain))
            {
                return false;
            }
            let Some(published) = result
                .published
                .and_then(|timestamp| DateTime::from_timestamp(timestamp, 0))
                .map(|date| date.date_naive())
            else {
                return true;
            };
            cutoff.is_none_or(|cutoff| published >= cutoff)
                && filters.date_from.is_none_or(|from| published >= from)
                && filters.date_to.is_none_or(|to| published <= to)
        })
        .collect()
}

/// Phase 2 ranking multiplier for a category's preferred domains.
pub fn category_boost(host: &str, category: Category) -> f64 {
    let domains = match category {
        Category::Papers => PAPERS_DOMAINS,
        Category::Code => CODE_DOMAINS,
        Category::General | Category::News => return 1.0,
    };
    if domains.iter().any(|domain| host_matches(host, domain)) {
        2.0
    } else {
        1.0
    }
}

/// One notice per filter a provider cannot apply.
pub fn notice(provider: &str, kind: FilterKind) -> String {
    match kind {
        FilterKind::Language => {
            format!(
                "{provider}: language filter not supported; results may include other languages"
            )
        }
        FilterKind::Category => {
            format!(
                "{provider}: category filter not supported; results may include other categories"
            )
        }
        other => format!(
            "{provider}: {} filter not supported; results may not match it",
            other.label()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn instant(date: NaiveDate) -> i64 {
        date.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp()
    }

    fn web(url: &str, published: Option<i64>) -> WebResult {
        WebResult {
            url: Url::parse(url).unwrap(),
            title: String::new(),
            snippet: String::new(),
            published,
            provider: None,
        }
    }

    #[test]
    fn normalizes_domains() {
        let filters = SearchFilters {
            include_domains: vec![
                "https://WWW.Example.com/x".into(),
                "example.com".into(),
                "EXAMPLE.com".into(),
            ],
            exclude_domains: vec!["*.Bad.example./path".into(), "bad.example".into()],
            ..Default::default()
        }
        .normalized()
        .unwrap();

        assert_eq!(filters.include_domains, ["example.com"]);
        assert_eq!(filters.exclude_domains, ["bad.example"]);
        assert!(matches!(
            SearchFilters {
                include_domains: vec!["not a domain".into()],
                ..Default::default()
            }
            .normalized(),
            Err(FilterError::BadDomain(_))
        ));
    }

    #[test]
    fn rejects_too_many_domains() {
        let include: Vec<String> = (0..301).map(|i| format!("d{i}.example.com")).collect();
        assert_eq!(
            SearchFilters {
                include_domains: include,
                ..Default::default()
            }
            .normalized()
            .unwrap_err(),
            FilterError::TooManyDomains
        );

        let exclude: Vec<String> = (0..151).map(|i| format!("d{i}.example.com")).collect();
        assert_eq!(
            SearchFilters {
                exclude_domains: exclude,
                ..Default::default()
            }
            .normalized()
            .unwrap_err(),
            FilterError::TooManyDomains
        );
    }

    #[test]
    fn recency_and_range_are_exclusive() {
        assert_eq!(
            SearchFilters {
                recency_days: Some(7),
                date_from: Some(day(2026, 1, 1)),
                ..Default::default()
            }
            .normalized()
            .unwrap_err(),
            FilterError::RecencyAndRange
        );
        assert_eq!(
            SearchFilters {
                recency_days: Some(0),
                ..Default::default()
            }
            .normalized()
            .unwrap_err(),
            FilterError::BadRecency
        );
        assert_eq!(
            SearchFilters {
                recency_days: Some(3_651),
                ..Default::default()
            }
            .normalized()
            .unwrap_err(),
            FilterError::BadRecency
        );
        assert_eq!(
            SearchFilters {
                date_from: Some(day(2026, 2, 1)),
                date_to: Some(day(2026, 1, 1)),
                ..Default::default()
            }
            .normalized()
            .unwrap_err(),
            FilterError::BadRange
        );
    }

    #[test]
    fn parses_language_names_and_codes() {
        let language = |value: &str| {
            SearchFilters {
                language: Some(value.into()),
                ..Default::default()
            }
            .normalized()
            .map(|filters| filters.language.unwrap())
        };

        assert_eq!(language("english").unwrap(), "en");
        assert_eq!(language("EN").unwrap(), "en");
        assert_eq!(language("German").unwrap(), "de");
        assert_eq!(language("zh-cn").unwrap(), "zh");
        assert_eq!(
            language("xx-yy-zz"),
            Err(FilterError::BadLanguage("xx-yy-zz".into()))
        );
        assert!(language("klingon").is_err());
    }

    #[test]
    fn parses_tavily_country_names() {
        let country = |value: &str| {
            SearchFilters {
                country: Some(value.into()),
                ..Default::default()
            }
            .normalized()
            .map(|filters| filters.country.unwrap())
        };

        assert_eq!(country("united states").unwrap(), "US");
        assert_eq!(country("japan").unwrap(), "JP");
        assert_eq!(country("de").unwrap(), "DE");
        assert_eq!(country("United Kingdom").unwrap(), "GB");
        assert_eq!(tavily_country_name("US"), Some("united states"));
        assert_eq!(tavily_country_name("GB"), Some("united kingdom"));
        assert!(country("atlantis").is_err());
    }

    #[test]
    fn host_matches_subdomains_only() {
        assert!(host_matches("a.example.com", "example.com"));
        assert!(host_matches("example.com", "example.com"));
        assert!(host_matches("EXAMPLE.com", "example.com"));
        assert!(!host_matches("badexample.com", "example.com"));
        assert!(!host_matches("example.com", "a.example.com"));
        assert!(!host_matches("", "example.com"));
    }

    #[test]
    fn post_filter_keeps_unknown_dates() {
        let filters = SearchFilters {
            include_domains: vec!["example.com".into()],
            date_from: Some(day(2026, 1, 1)),
            date_to: Some(day(2026, 1, 31)),
            ..Default::default()
        };
        let results = vec![
            web("https://a.example.com/unknown", None),
            web(
                "https://example.com/inside",
                Some(instant(day(2026, 1, 15))),
            ),
            web(
                "https://example.com/outside",
                Some(instant(day(2026, 3, 1))),
            ),
            web("https://other.com/unknown", None),
        ];

        let kept: Vec<String> = post_filter_web(results, &filters, day(2026, 2, 1))
            .into_iter()
            .map(|result| result.url.to_string())
            .collect();

        assert_eq!(
            kept,
            [
                "https://a.example.com/unknown",
                "https://example.com/inside"
            ]
        );
    }

    #[test]
    fn category_boost_lists() {
        assert_eq!(category_boost("arxiv.org", Category::Papers), 2.0);
        assert_eq!(category_boost("www.arxiv.org", Category::Papers), 2.0);
        assert_eq!(category_boost("github.com", Category::Code), 2.0);
        assert_eq!(category_boost("arxiv.org", Category::Code), 1.0);
        assert_eq!(category_boost("example.com", Category::News), 1.0);
    }

    #[test]
    fn sources_deduped_in_normalized() {
        let f = SearchFilters {
            sources: vec![SourceName::Arxiv, SourceName::Github, SourceName::Arxiv],
            ..SearchFilters::default()
        };
        assert_eq!(
            f.normalized().unwrap().sources,
            [SourceName::Arxiv, SourceName::Github]
        );
    }

    #[test]
    fn notice_wording() {
        assert_eq!(
            notice("tavily", FilterKind::Language),
            "tavily: language filter not supported; results may include other languages"
        );
        assert_eq!(
            notice("searxng", FilterKind::IncludeDomains),
            "searxng: domain filter not supported; results may not match it"
        );
        assert_eq!(
            notice("brave", FilterKind::Category),
            "brave: category filter not supported; results may include other categories"
        );
        assert_eq!(FilterKind::DateRange.label(), "date range");
        assert_eq!(FilterKind::ExcludeDomains.label(), "exclude-domain");
    }
}
