#![cfg(feature = "serializer")]
//! A serializer's `validate()` refuses what the model write would refuse:
//! named validators, and `""` on a non-blank `choices` field. No database.

use rustango::api::serializer::ModelSerializer;
use rustango::sql::Auto;
use rustango::Serializer;

#[derive(rustango::Model, Clone)]
#[rustango(table = "smr_account", app = "smr")]
pub struct Account {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40, validators = "email")]
    pub email: String,
    #[rustango(max_length = 8, choices = "draft:Draft, live:Live")]
    pub status: String,
    #[rustango(max_length = 8, blank, choices = "a:A, b:B")]
    pub tier: String,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Account)]
struct AccountIn {
    email: String,
    status: String,
    tier: String,
}

/// A body with every field sent: `validate()` checks all of them.
fn check(email: &str, status: &str, tier: &str) -> Result<(), rustango::forms::FormErrors> {
    AccountIn::from_writable_json(&serde_json::json!({
        "email": email, "status": status, "tier": tier,
    }))
    .expect("body parses")
    .validate()
}

#[test]
fn a_named_validator_runs() {
    let err = check("nope", "live", "").expect_err("not an email");
    assert_eq!(err.get("email").len(), 1, "{:?}", err.fields());
    assert!(check("a@b.co", "live", "").is_ok());
}

#[test]
fn an_empty_value_on_a_non_blank_choice_is_refused() {
    let err = check("a@b.co", "", "").expect_err("blank status");
    assert_eq!(err.get("status").len(), 1, "{:?}", err.fields());
}

#[test]
fn a_blank_choice_field_still_takes_an_empty_value() {
    assert!(check("a@b.co", "live", "").is_ok());
    assert!(check("a@b.co", "live", "a").is_ok());
}

#[test]
fn a_bad_choice_is_reported_once() {
    let err = check("a@b.co", "zzz", "").expect_err("bad choice");
    assert_eq!(err.get("status").len(), 1, "{:?}", err.fields());
}
