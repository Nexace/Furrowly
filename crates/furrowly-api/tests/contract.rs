use std::fs;
use std::path::PathBuf;

use furrowly_api::proto::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1")
}

fn fixture_names(suffix: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(fixtures_dir())
        .expect("read fixture dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .into_string()
                .expect("utf8 file name")
        })
        .filter(|name| name.ends_with(suffix))
        .collect();
    names.sort();
    names
}

fn roundtrip<T: DeserializeOwned + Serialize>(params: &Value) -> Value {
    let typed: T = serde_json::from_value(params.clone()).expect("params parse");
    serde_json::to_value(typed).expect("params serialize")
}

fn params_roundtrip(method: &str, params: &Value) -> Value {
    match method {
        method::HELLO => roundtrip::<HelloParams>(params),
        method::SEARCH => roundtrip::<SearchParams>(params),
        method::PAGE_GET => roundtrip::<PageParams>(params),
        method::INDEX_ADD => roundtrip::<UrlParams>(params),
        method::INDEX_STATUS => roundtrip::<Empty>(params),
        method::INDEX_DOMAINS => roundtrip::<DomainsParams>(params),
        method::INDEX_CLEAR => roundtrip::<ClearParams>(params),
        method::FEEDBACK_SET => roundtrip::<FeedbackParams>(params),
        method::FEEDBACK_RESET => roundtrip::<Empty>(params),
        method::HISTORY_LIST => roundtrip::<HistoryParams>(params),
        method::HISTORY_CLEAR => roundtrip::<Empty>(params),
        method::SETTINGS_GET => roundtrip::<Empty>(params),
        method::SETTINGS_UPDATE => roundtrip::<SettingsPatchDto>(params),
        method::HTTP_TOKEN => roundtrip::<Empty>(params),
        method::HTTP_ROTATE_TOKEN => roundtrip::<Empty>(params),
        method::RESOURCES_GET => roundtrip::<Empty>(params),
        method::PINS_LIST => roundtrip::<Empty>(params),
        method::PINS_ADD => roundtrip::<UrlParams>(params),
        method::PINS_REMOVE => roundtrip::<UrlParams>(params),
        method::CRAWL_QUEUE => roundtrip::<QueueParams>(params),
        other => panic!("no params type for {other}"),
    }
}

fn assert_result_parses(method: &str, result: &Value) {
    match method {
        method::HELLO => {
            serde_json::from_value::<HelloResult>(result.clone()).expect("hello result");
        }
        method::SEARCH => {
            serde_json::from_value::<SearchResponseDto>(result.clone()).expect("search result");
        }
        method::PAGE_GET => {
            serde_json::from_value::<PageDto>(result.clone()).expect("page.get result");
        }
        method::INDEX_ADD => {
            serde_json::from_value::<IndexOutcomeDto>(result.clone()).expect("index.add result");
        }
        method::INDEX_STATUS => {
            serde_json::from_value::<IndexStatusDto>(result.clone()).expect("index.status result");
        }
        method::INDEX_DOMAINS => {
            serde_json::from_value::<Vec<DomainDto>>(result.clone()).expect("index.domains result");
        }
        method::INDEX_CLEAR => {
            serde_json::from_value::<ClearResultDto>(result.clone()).expect("index.clear result");
        }
        method::FEEDBACK_SET => {
            serde_json::from_value::<Empty>(result.clone()).expect("feedback.set result");
        }
        method::FEEDBACK_RESET => {
            serde_json::from_value::<Empty>(result.clone()).expect("feedback.reset result");
        }
        method::HISTORY_LIST => {
            serde_json::from_value::<Vec<HistoryEntryDto>>(result.clone())
                .expect("history.list result");
        }
        method::HISTORY_CLEAR => {
            serde_json::from_value::<Empty>(result.clone()).expect("history.clear result");
        }
        method::SETTINGS_GET | method::SETTINGS_UPDATE => {
            serde_json::from_value::<SettingsDto>(result.clone()).expect("settings result");
        }
        method::HTTP_TOKEN | method::HTTP_ROTATE_TOKEN => {
            serde_json::from_value::<TokenDto>(result.clone()).expect("token result");
        }
        method::RESOURCES_GET => {
            serde_json::from_value::<ResourcesDto>(result.clone()).expect("resources.get result");
        }
        method::PINS_LIST => {
            serde_json::from_value::<Vec<PinDto>>(result.clone()).expect("pins.list result");
        }
        method::PINS_ADD => {
            serde_json::from_value::<Empty>(result.clone()).expect("pins.add result");
        }
        method::PINS_REMOVE => {
            serde_json::from_value::<Empty>(result.clone()).expect("pins.remove result");
        }
        method::CRAWL_QUEUE => {
            serde_json::from_value::<Vec<QueueItemDto>>(result.clone())
                .expect("crawl.queue result");
        }
        other => panic!("no result type for {other}"),
    }
}

#[test]
fn every_request_fixture_roundtrips() {
    let names = fixture_names(".request.json");
    assert!(!names.is_empty(), "no request fixtures found");
    for name in names {
        let text = fs::read_to_string(fixtures_dir().join(&name)).expect("read fixture");
        let request: Request = serde_json::from_str(&text).expect("request envelope parses");
        let fixture: Value = serde_json::from_str(&text).expect("fixture is json");
        let expected = fixture.get("params").cloned().expect("params present");
        let actual = params_roundtrip(&request.method, &request.params);
        assert_eq!(actual, expected, "params roundtrip mismatch for {name}");
    }
}

#[test]
fn every_response_fixture_parses() {
    let names = fixture_names(".response.json");
    assert_eq!(names.len(), 20, "expected one response fixture per method");
    for name in names {
        let text = fs::read_to_string(fixtures_dir().join(&name)).expect("read fixture");
        let response: Response = serde_json::from_str(&text).expect("response envelope parses");
        let result = response.result.expect("result present");
        let method = name.strip_suffix(".response.json").expect("suffix");
        assert_result_parses(method, &result);
    }
}

#[test]
fn defaults_and_caps_are_declared() {
    let params: SearchParams = serde_json::from_str(r#"{"query":"x"}"#).unwrap();
    assert_eq!(params.limit, SEARCH_LIMIT_DEFAULT);
    assert_eq!(params.limit, 20);
    assert_eq!(params.mode, ApiMode::Hybrid);
    assert!(params.record_history);

    assert_eq!(SEARCH_LIMIT_MAX, 50);
    assert_eq!(DOMAINS_LIMIT_MAX, 1000);
    assert_eq!(HISTORY_LIMIT_MAX, 100);
    assert_eq!(QUEUE_LIMIT_MAX, 200);
    const {
        assert!(SEARCH_LIMIT_DEFAULT <= SEARCH_LIMIT_MAX);
        assert!(DOMAINS_LIMIT_DEFAULT <= DOMAINS_LIMIT_MAX);
        assert!(HISTORY_LIMIT_DEFAULT <= HISTORY_LIMIT_MAX);
        assert!(QUEUE_LIMIT_DEFAULT <= QUEUE_LIMIT_MAX);
    }
    assert_eq!(
        HTTP_PORT_DEFAULT, 47615,
        "http port default mirrors core api.port"
    );
}

#[test]
fn settings_with_no_providers_parse() {
    // A variant of the settings fixture; a new fixture file would break the one-per-method count.
    let text = fs::read_to_string(fixtures_dir().join("settings.get.response.json")).unwrap();
    let response: Response = serde_json::from_str(&text).unwrap();
    let mut result = response.result.expect("result present");
    result["providers"] = json!([]);
    assert_result_parses(method::SETTINGS_GET, &result);
    assert_result_parses(method::SETTINGS_UPDATE, &result);
    let patch = json!({"providers": []});
    assert_eq!(params_roundtrip(method::SETTINGS_UPDATE, &patch), patch);
}

#[test]
fn provider_dto_has_no_key_field() {
    let value = serde_json::to_value(ProviderDto::Brave { key_set: true }).unwrap();
    assert_eq!(value, json!({"type": "brave", "key_set": true}));
    assert!(value.get("api_key").is_none());
}

#[test]
fn origin_serializes_with_kind_tag() {
    assert_eq!(
        serde_json::to_value(OriginDto::Live {
            provider: "searxng".into()
        })
        .unwrap(),
        json!({"kind": "live", "provider": "searxng"})
    );
    assert_eq!(
        serde_json::to_value(OriginDto::Local).unwrap(),
        json!({"kind": "local"})
    );
    assert_eq!(
        serde_json::to_value(OriginDto::Both {
            provider: "brave".into()
        })
        .unwrap(),
        json!({"kind": "both", "provider": "brave"})
    );
    assert_eq!(
        serde_json::to_value(OriginDto::Other("future".into())).unwrap(),
        json!({"kind": "future"})
    );
    let parsed: OriginDto = serde_json::from_value(json!({"kind": "future", "x": 1})).unwrap();
    assert_eq!(parsed, OriginDto::Other("future".into()));
}

#[test]
fn fixture_methods_cover_method_table() {
    let request_methods: Vec<String> = fixture_names(".request.json")
        .iter()
        .map(|name| {
            name.strip_suffix(".request.json")
                .expect("request suffix")
                .to_string()
        })
        .collect();
    let response_methods: Vec<String> = fixture_names(".response.json")
        .iter()
        .map(|name| {
            name.strip_suffix(".response.json")
                .expect("response suffix")
                .to_string()
        })
        .collect();

    assert_eq!(method::ALL.len(), 20, "method table has 20 entries");
    let mut table = method::ALL.to_vec();
    table.sort_unstable();
    let table_len = table.len();
    table.dedup();
    assert_eq!(table.len(), table_len, "method::ALL has duplicates");

    let mut requests = request_methods.clone();
    requests.sort_unstable();
    let request_len = requests.len();
    requests.dedup();
    assert_eq!(requests.len(), request_len, "duplicate request fixtures");

    let mut responses = response_methods.clone();
    responses.sort_unstable();
    let response_len = responses.len();
    responses.dedup();
    assert_eq!(responses.len(), response_len, "duplicate response fixtures");

    assert_eq!(
        requests, table,
        "request fixtures do not match method table"
    );
    assert_eq!(
        responses, table,
        "response fixtures do not match method table"
    );
    assert_eq!(
        requests, responses,
        "every request fixture needs a matching response fixture"
    );
}

#[test]
fn future_response_fixture_is_tolerated() {
    let text = fs::read_to_string(fixtures_dir().join("search.response.future.json"))
        .expect("read future fixture");
    let response: Response = serde_json::from_str(&text).expect("future envelope parses");
    let result = response.result.expect("result present");
    let dto: SearchResponseDto =
        serde_json::from_value(result).expect("future search result parses");
    let last = dto.results.last().expect("at least one result");
    assert_eq!(last.origin, OriginDto::Other("future".into()));
    assert_eq!(
        serde_json::to_value(&last.origin).unwrap(),
        json!({"kind": "future"})
    );
}

#[test]
fn error_fixtures_parse() {
    let cases = [
        ("error.unsupported_version.json", code::UNSUPPORTED_VERSION),
        ("error.handshake_required.json", code::HANDSHAKE_REQUIRED),
    ];
    for (name, expected_code) in cases {
        let text = fs::read_to_string(fixtures_dir().join(name)).expect("read error fixture");
        let response: Response = serde_json::from_str(&text).expect("error envelope parses");
        assert!(response.result.is_none(), "{name} must not carry a result");
        let error = response.error.expect("error present");
        assert_eq!(error.code, expected_code, "wrong code in {name}");
    }
}

/// The later v1 additions keep their fixtures in `added/`, outside the base method table.
#[test]
fn added_method_fixtures_roundtrip_and_parse() {
    let dir = fixtures_dir().join("added");
    let read = |name: String| -> Value {
        serde_json::from_str(&fs::read_to_string(dir.join(&name)).expect("read fixture"))
            .expect("fixture is json")
    };
    let mut files: Vec<String> = fs::read_dir(&dir)
        .expect("read added fixtures")
        .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
        .collect();
    files.sort();
    let mut want: Vec<String> = method::ADDED
        .iter()
        .flat_map(|m| [format!("{m}.request.json"), format!("{m}.response.json")])
        .collect();
    want.sort();
    assert_eq!(files, want);

    for m in method::ADDED {
        let request = read(format!("{m}.request.json"));
        assert_eq!(request["method"], *m);
        let params = &request["params"];
        let back = match *m {
            method::TOOLS_CALL => roundtrip::<ToolsCallParams>(params),
            method::PROVIDERS_TEST => roundtrip::<ProviderTestParams>(params),
            method::MODELS_STATUS => roundtrip::<Empty>(params),
            method::INDEX_EXCLUDED_DOMAINS => roundtrip::<Empty>(params),
            method::INDEX_PAGES => roundtrip::<DomainPagesParams>(params),
            method::INDEX_FORGET => roundtrip::<UrlParams>(params),
            method::DATASET_LIST => roundtrip::<DatasetListParams>(params),
            method::MODELS_INSTALL => roundtrip::<ModelNameParams>(params),
            other => panic!("no params type for {other}"),
        };
        assert_eq!(&back, params, "{m}");

        let result = read(format!("{m}.response.json"))["result"].clone();
        match *m {
            method::TOOLS_CALL => {
                serde_json::from_value::<ToolResultDto>(result).expect("tools.call result");
            }
            method::PROVIDERS_TEST => {
                serde_json::from_value::<ProviderTestResultDto>(result)
                    .expect("providers.test result");
            }
            method::MODELS_STATUS => {
                let models: Vec<ModelDto> = serde_json::from_value(result).expect("models");
                assert_eq!(models[0].kind, ModelKind::Reranker);
                assert!(models[1].installing.is_some());
            }
            method::MODELS_INSTALL => {
                serde_json::from_value::<Empty>(result).expect("models.install result");
            }
            method::INDEX_EXCLUDED_DOMAINS => {
                serde_json::from_value::<Vec<String>>(result).expect("excluded domains");
            }
            method::INDEX_PAGES => {
                serde_json::from_value::<DomainPagesDto>(result).expect("index.pages result");
            }
            method::INDEX_FORGET => {
                serde_json::from_value::<ForgetResultDto>(result).expect("index.forget result");
            }
            method::DATASET_LIST => {
                serde_json::from_value::<DatasetListDto>(result).expect("dataset.list result");
            }
            other => panic!("no result type for {other}"),
        }
    }
}

#[test]
fn added_names_do_not_clash_with_the_base_table() {
    for m in method::ADDED {
        assert!(!method::ALL.contains(m), "{m}");
    }
    let classes: Vec<ProviderErrorClass> = serde_json::from_value(json!([
        "auth",
        "network",
        "rate_limited",
        "bad_url",
        "not_configured",
        "other",
        "from_the_future"
    ]))
    .unwrap();
    assert_eq!(classes.last(), Some(&ProviderErrorClass::Unknown));
    // An older core's settings lack the extended fields and still parse.
    let text = fs::read_to_string(fixtures_dir().join("settings.update.response.json")).unwrap();
    let old: Response = serde_json::from_str(&text).unwrap();
    let settings: SettingsDto = serde_json::from_value(old.result.unwrap()).unwrap();
    assert_eq!(settings.semantic_enabled, None);
    assert_eq!(settings.team, None);
}
