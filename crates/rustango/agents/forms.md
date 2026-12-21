# Forms

A form struct turns the text fields of an HTML form into typed values and collects every mistake in one go. Cargo feature: `forms`; other names: form validation, input parsing, `#[derive(Form)]`, `FormErrors`, contact form.

## When to use

- Use it for a form with no table behind it, such as a contact page, or to add rules to a create page.
- For a create or edit page of a model use `CreateView`, see [HTML views](html-views.md). For JSON use a [serializer](serializers.md).

## Cargo feature

`forms` (in `batteries`). `FormView` also needs `template_views`.

## Example

```rust
use std::collections::HashMap;

use rustango::forms::{Form as _, FormErrors};
use rustango::Form;

#[derive(Form, Debug)]
#[form(validate = "check")]
pub struct Contact {
    #[form(min_length = 1, max_length = 64)]
    pub name: String,
    #[form(clean = "lower")]
    pub email: String,
    #[form(min = 0, max = 150)]
    pub age: Option<i32>, // may stay empty
    pub newsletter: bool, // a missing checkbox is false
}

impl Contact {
    /// One field: change the value or refuse it.
    fn lower(value: &str) -> Result<String, String> {
        Ok(value.trim().to_lowercase())
    }
    /// The whole form.
    fn check(&self) -> Result<(), FormErrors> {
        let mut errors = FormErrors::default();
        if self.name == self.email {
            errors.add_non_field("Name and email are the same.");
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

fn main() {
    let mut data = HashMap::from([("email".to_owned(), "ADA@x.org".to_owned())]);
    let errors = Contact::parse(&data).unwrap_err();
    assert!(!errors.get("name").is_empty()); // "name" is missing

    data.insert("name".into(), "Ada".into());
    assert_eq!(Contact::parse(&data).unwrap().email, "ada@x.org");
}
```

## Options

- Field: `min`, `max`, `min_length`, `max_length`, `clean = "fn"`. Struct: `validate = "fn"`.
- `FormView::<Contact>::for_form(handler).template("contact.html").success_url("/thanks").router("/contact", tera)` serves the page.
- `CreateView` and `UpdateView`: `.form::<Contact>()` runs these rules before the save.
- `cargo run -- make:form ContactForm` writes a first version.

## Errors

- `FormErrors`: `.fields()` maps a field name to its messages, `.non_field()` holds the rest.

## Traps

- `.form::<F>()` only checks. The values that `clean` changed are not the ones saved.
- `parse` takes a map of strings: in your own handler use `axum::Form<HashMap<String, String>>`.
- `parse` does no CSRF check. The views do it; your own route needs `Cli::with_csrf()`.

## Full guide

[HTML views](https://github.com/ujeenet/rustango/blob/main/docs/html-views.md)
