//! A `ViewSet` JSON body stores values as sent: `""` is not `null`, a
//! decimal number keeps its digits, a non-finite float is refused, and a
//! JSON value that does not fit its field is refused, not turned into text.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    any(feature = "admin", feature = "tenancy")
))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rust_decimal::Decimal;
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vsjv_item", app = "vsjv")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub nickname: Option<String>,
    pub amount: Option<Decimal>,
    pub ratio: Option<f64>,
    #[rustango(default = "0")]
    pub qty: i64,
    /// NOT NULL but `blank`: a `null` must not slip in as `""`.
    #[rustango(blank, max_length = 32, default = "'x'")]
    pub label: String,
    pub flag: bool,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
}

async fn send(pool: &Pool, method: Method, uri: &str, body: &str) -> (StatusCode, String) {
    let app = ViewSet::for_model(
        Item::SCHEMA,
        &["id", "nickname", "amount", "ratio", "qty", "label", "flag"],
    )
    .allow_anonymous()
    .router("/items", pool.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn rows(pool: &Pool) -> Vec<Item> {
    let mut rows: Vec<Item> = Item::objects().fetch(pool).await.expect("fetch");
    rows.sort_by_key(|r| *r.id.get().expect("pk"));
    rows
}

async fn clear(pool: &Pool) {
    for r in rows(pool).await {
        r.delete(pool).await.expect("clear");
    }
}

/// Create, bulk create, PUT and PATCH keep `""` apart from `null`.
/// Single and bulk creates inside a caller's `atomic` block roll back with it.
async fn writes_roll_back_with_the_callers_block(pool: &Pool) {
    let q = pool.clone();
    let res: Result<(), rustango::sql::ExecError> = rustango::atomic!(pool, |_tx| {
        let (status, body) = send(&q, Method::POST, "/items", r#"{"qty":1}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let bulk = r#"[{"qty":2},{"qty":3}]"#;
        let (status, body) = send(&q, Method::POST, "/items", bulk).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Err(rustango::sql::ExecError::Sql(
            rustango::sql::SqlError::EmptyInList,
        ))
    })
    .await;
    assert!(res.is_err());
    assert!(rows(pool).await.is_empty(), "a create outlived the block");
}

async fn empty_string_is_not_null(pool: &Pool) {
    let nick = |rows: &[Item]| rows.iter().map(|r| r.nickname.clone()).collect::<Vec<_>>();
    let (status, body) = send(pool, Method::POST, "/items", r#"{"nickname":""}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = send(pool, Method::POST, "/items", r#"{"nickname":null}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bulk = r#"[{"nickname":""},{"nickname":null}]"#;
    let (status, body) = send(pool, Method::POST, "/items", bulk).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let got = rows(pool).await;
    assert_eq!(
        nick(&got),
        [Some(String::new()), None, Some(String::new()), None]
    );

    let (a, b) = (
        got[0].id.get().copied().unwrap(),
        got[1].id.get().copied().unwrap(),
    );
    // PUT sends every NOT NULL field too.
    for (method, rest) in [
        (Method::PUT, r#","qty":0,"label":"x""#),
        (Method::PATCH, ""),
    ] {
        let (status, body) = send(
            pool,
            method.clone(),
            &format!("/items/{b}"),
            &format!(r#"{{"nickname":""{rest}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{method}: {body}");
        let (status, body) = send(
            pool,
            method.clone(),
            &format!("/items/{a}"),
            &format!(r#"{{"nickname":null{rest}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{method}: {body}");
        let got = rows(pool).await;
        assert_eq!(
            (got[0].nickname.clone(), got[1].nickname.clone()),
            (None, Some(String::new())),
            "{method}"
        );
        // Swap back for the next method.
        send(
            pool,
            Method::PATCH,
            &format!("/items/{a}"),
            r#"{"nickname":""}"#,
        )
        .await;
        send(
            pool,
            Method::PATCH,
            &format!("/items/{b}"),
            r#"{"nickname":null}"#,
        )
        .await;
    }
    clear(pool).await;
}

/// The value the ORM stores for `text` written as an exact `Decimal`.
async fn stored_exact(pool: &Pool, text: &str) -> Option<Decimal> {
    let mut item = Item {
        id: Auto::default(),
        nickname: None,
        amount: Some(text.parse().expect("decimal")),
        ratio: None,
        qty: 0,
        label: String::new(),
        flag: false,
    };
    item.insert(pool).await.expect("insert");
    let id = *item.id.get().expect("pk");
    let got = rows(pool)
        .await
        .into_iter()
        .find(|r| r.id.get() == Some(&id))
        .unwrap();
    clear(pool).await;
    got.amount
}

/// A decimal sent as a JSON number is stored as the ORM stores its exact
/// text, not as the nearest f64.
async fn decimal_number_keeps_its_digits(pool: &Pool) {
    let keeps_digits = rustango::by_dialect! { pool,
        postgres => true, because "NUMERIC keeps every digit",
        mysql => true, because "DECIMAL(65, 28) keeps these digits",
        sqlite => false, because "NUMERIC affinity keeps 15 digits, no more than an f64",
    };
    // Skipped where the column holds no more than an f64: nothing to tell apart.
    if !keeps_digits.value {
        eprintln!("skipped: {}", keeps_digits.why);
        return;
    }
    for text in ["1.234567890123456789", "12345678901234567.89"] {
        let want = stored_exact(pool, text).await;
        let (status, body) = send(
            pool,
            Method::POST,
            "/items",
            &format!(r#"{{"amount":{text}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let bulk = format!(r#"[{{"amount":{text}}}]"#);
        let (status, body) = send(pool, Method::POST, "/items", &bulk).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = rows(pool).await[0].id.get().copied().unwrap();
        let (status, body) = send(
            pool,
            Method::PATCH,
            &format!("/items/{id}"),
            &format!(r#"{{"amount":{text}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let got: Vec<_> = rows(pool).await.into_iter().map(|r| r.amount).collect();
        assert_eq!(got, [want, want], "{text}");
        clear(pool).await;
    }
}

/// NaN and infinity are a 400, not a NULL or a driver error.
async fn non_finite_float_is_refused(pool: &Pool) {
    for bad in ["NaN", "inf", "-infinity"] {
        let (status, body) = send(
            pool,
            Method::POST,
            "/items",
            &format!(r#"{{"ratio":"{bad}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    assert!(rows(pool).await.is_empty());
}

/// A NUL byte in a create, bulk create, PUT, PATCH or urlencoded body is a
/// 400 on every backend, and nothing is written.
async fn a_nul_byte_in_a_body_is_400(pool: &Pool) {
    let (status, body) = send(pool, Method::POST, "/items", r#"{"nickname":"n"}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = rows(pool).await[0].id.get().copied().unwrap();
    let item = format!("/items/{id}");
    for (method, uri, body) in [
        (Method::POST, "/items", r#"{"nickname":"a\u0000b"}"#),
        (
            Method::POST,
            "/items",
            r#"[{"nickname":"ok"},{"nickname":"a\u0000b"}]"#,
        ),
        (
            Method::PUT,
            item.as_str(),
            r#"{"nickname":"a\u0000b","qty":0,"label":"x"}"#,
        ),
        (Method::PATCH, item.as_str(), r#"{"label":"a\u0000b"}"#),
    ] {
        let (status, resp) = send(pool, method.clone(), uri, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {body}: {resp}");
        assert!(resp.contains("NUL"), "{method} {body}: {resp}");
    }
    let app = ViewSet::for_model(Item::SCHEMA, &["id", "nickname", "qty", "label"])
        .allow_anonymous()
        .accept_forms()
        .router("/items", pool.clone());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/items")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("nickname=a%00b"))
        .unwrap();
    let status = app.oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::BAD_REQUEST, "urlencoded");
    let got = rows(pool).await;
    assert_eq!(got.len(), 1, "a refused create wrote");
    assert_eq!(
        (got[0].nickname.as_deref(), got[0].label.as_str()),
        (Some("n"), "x")
    );
    clear(pool).await;
}

/// `null` on a NOT NULL field is a 400 on PUT and PATCH, never a skip,
/// a NULL or a `""`.
async fn null_on_a_not_null_field_is_refused(pool: &Pool) {
    let (status, body) = send(pool, Method::POST, "/items", r#"{"qty":3,"label":"a"}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = rows(pool).await[0].id.get().copied().unwrap();
    for (method, body) in [
        (Method::PUT, r#"{"qty":null,"label":"a"}"#),
        (Method::PATCH, r#"{"qty":null}"#),
        (Method::PATCH, r#"{"label":null}"#),
    ] {
        let (status, resp) = send(pool, method.clone(), &format!("/items/{id}"), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {body}: {resp}");
    }
    let row = &rows(pool).await[0];
    assert_eq!((row.qty, row.label.as_str()), (3, "a"));
    clear(pool).await;
}

async fn post_form(pool: &Pool, body: &str) -> StatusCode {
    let app = ViewSet::for_model(Item::SCHEMA, &["id", "nickname", "qty", "label", "flag"])
        .allow_anonymous()
        .accept_forms()
        .router("/items", pool.clone());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/items")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .unwrap();
    app.oneshot(req).await.unwrap().status()
}

/// A number, bool, array or object is refused where it does not fit, on
/// create, bulk create and PATCH; JSON strings and form posts read as before.
async fn a_json_value_keeps_its_type(pool: &Pool) {
    let (status, body) = send(pool, Method::POST, "/items", r#"{"nickname":"n"}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = rows(pool).await[0].id.get().copied().unwrap();
    let item = format!("/items/{id}");
    for (method, uri, body) in [
        (Method::POST, "/items", r#"{"nickname":5}"#),
        (Method::POST, "/items", r#"{"nickname":1e2}"#),
        (Method::POST, "/items", r#"{"nickname":true}"#),
        (Method::POST, "/items", r#"{"nickname":["a"]}"#),
        (Method::POST, "/items", r#"{"nickname":{"a":1}}"#),
        (Method::POST, "/items", r#"{"flag":1}"#),
        (
            Method::POST,
            "/items",
            r#"[{"nickname":"ok"},{"nickname":5}]"#,
        ),
        (Method::PATCH, item.as_str(), r#"{"nickname":false}"#),
        (Method::PATCH, item.as_str(), r#"{"flag":0}"#),
    ] {
        let (status, resp) = send(pool, method.clone(), uri, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {body}: {resp}");
    }
    let got = rows(pool).await;
    assert_eq!(got.len(), 1, "a refused write stored a row");
    assert_eq!(
        (got[0].nickname.as_deref(), got[0].flag),
        (Some("n"), false)
    );
    clear(pool).await;

    // Unchanged: a JSON bool, and text a field parses.
    for body in [
        r#"{"flag":true,"qty":2}"#,
        r#"{"flag":"true","qty":"7","nickname":"5"}"#,
    ] {
        let (status, resp) = send(pool, Method::POST, "/items", body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}: {resp}");
    }
    // Unchanged form posts: text, a ticked box, blank as NULL.
    assert_eq!(
        post_form(pool, "nickname=5&flag=on&qty=3").await,
        StatusCode::CREATED
    );
    assert_eq!(
        post_form(pool, "nickname=&flag=&qty=4").await,
        StatusCode::CREATED
    );
    let got: Vec<_> = rows(pool)
        .await
        .into_iter()
        .map(|r| (r.nickname, r.flag, r.qty))
        .collect();
    assert_eq!(
        got,
        [
            (None, true, 2),
            (Some("5".to_owned()), true, 7),
            (Some("5".to_owned()), true, 3),
            (None, false, 4),
        ]
    );
    clear(pool).await;
}

/// `ModelFormFor::from_json` applies the same type rules as a ViewSet body.
async fn a_model_form_json_value_keeps_its_type(pool: &Pool) {
    use rustango::forms::ModelFormFor;
    for body in [
        serde_json::json!({"nickname": 5}),
        serde_json::json!({"nickname": true}),
        serde_json::json!({"nickname": ["a"]}),
        serde_json::json!({"nickname": {"a": 1}}),
        serde_json::json!({"flag": 1}),
        serde_json::json!({"qty": true}),
    ] {
        let mut body = body;
        if body.get("qty").is_none() {
            body["qty"] = 0.into();
        }
        body["label"] = "x".into();
        assert!(ModelFormFor::<Item>::from_json(&body).is_err(), "{body}");
    }
    // Unchanged: JSON strings a field parses, `""` apart from `null`.
    for body in [
        serde_json::json!({"nickname": "5", "flag": "true", "qty": "7", "label": "x"}),
        serde_json::json!({"nickname": "", "flag": true, "qty": 2, "label": "x"}),
        serde_json::json!({"nickname": null, "flag": false, "qty": 3, "label": "x"}),
    ] {
        let mf = ModelFormFor::<Item>::from_json(&body).expect("valid");
        rustango::sql::insert_pool(&mf.into_insert_query(), pool)
            .await
            .expect("insert");
    }
    let got: Vec<_> = rows(pool)
        .await
        .into_iter()
        .map(|r| (r.nickname, r.flag, r.qty))
        .collect();
    assert_eq!(
        got,
        [
            (Some("5".to_owned()), true, 7),
            (Some(String::new()), true, 2),
            (None, false, 3),
        ]
    );
    clear(pool).await;
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_json_value_keeps_its_type,
        a_model_form_json_value_keeps_its_type,
        writes_roll_back_with_the_callers_block,
        a_nul_byte_in_a_body_is_400,
        null_on_a_not_null_field_is_refused,
        empty_string_is_not_null,
        decimal_number_keeps_its_digits,
        non_finite_float_is_refused,
    ],
}

/// A `null` reaches the model field a serializer `source` renames.
#[cfg(feature = "serializer")]
mod renamed {
    use super::*;
    use rustango::Serializer;

    #[derive(Model, Debug, Clone, serde::Serialize, serde::Deserialize)]
    #[rustango(table = "vsjv_note", app = "vsjv")]
    pub struct Note {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 32)]
        pub memo: Option<String>,
    }

    #[derive(Serializer, serde::Deserialize, Default)]
    #[serializer(model = Note)]
    struct NoteSerializer {
        pub id: Auto<i64>,
        /// JSON key `remark`, model field `memo`.
        #[serializer(source = "memo")]
        pub remark: Option<String>,
    }

    async fn setup(pool: &Pool) {
        rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    }

    async fn send(pool: &Pool, method: Method, uri: &str, body: &str) -> (StatusCode, String) {
        let app = ViewSet::for_model(Note::SCHEMA, &["id", "memo"])
            .serializer::<NoteSerializer>()
            .allow_anonymous()
            .router("/notes", pool.clone());
        let resp = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn memos(pool: &Pool) -> Vec<(i64, Option<String>)> {
        let rows: Vec<Note> = Note::objects().fetch(pool).await.expect("fetch");
        let mut out: Vec<_> = rows
            .into_iter()
            .map(|r| (*r.id.get().expect("pk"), r.memo))
            .collect();
        out.sort();
        out
    }

    async fn renamed_null_is_null(pool: &Pool) {
        for body in [r#"{"remark":""}"#, r#"{"remark":null}"#] {
            let (status, resp) = send(pool, Method::POST, "/notes", body).await;
            assert_eq!(status, StatusCode::CREATED, "{body}: {resp}");
        }
        let got = memos(pool).await;
        assert_eq!(got[0].1.as_deref(), Some(""));
        assert_eq!(got[1].1, None);
        let id = got[0].0;
        for method in [Method::PUT, Method::PATCH] {
            send(
                pool,
                Method::PATCH,
                &format!("/notes/{id}"),
                r#"{"remark":""}"#,
            )
            .await;
            let (status, resp) = send(
                pool,
                method.clone(),
                &format!("/notes/{id}"),
                r#"{"remark":null}"#,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{method}: {resp}");
            assert_eq!(memos(pool).await[0].1, None, "{method}");
        }
    }

    tri_dialect_test! {
        setup: setup,
        scenarios: [renamed_null_is_null],
    }
}
