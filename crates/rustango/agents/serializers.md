# Serializers

A serializer decides how a model looks as JSON: which fields go out, which may come in, and which values are valid. Cargo feature: `serializer`; other names: DTO, API resource, schema, response model, input validation.

## When to use

- Use it when the JSON must differ from the table: rename, hide, compute, nest or validate fields.
- Don't use it to save: `row.save(&pool)` or a [ViewSet](viewsets.md) does that.
- For plain input in your own handler, `rustango::http::Json<T>` is enough, see [errors](errors.md).

## Cargo feature

`serializer` (default).

## Example

```rust
use rustango::api::serializer::ModelSerializer;
use rustango::prelude::*;
use rustango::Serializer;
use serde_json::json;

#[derive(Model, Debug, Clone)]
#[rustango(table = "posts")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    #[serializer(min_length = 3)]
    pub title: String,
    #[serializer(source = "body")] // JSON key `content`, column `body`
    pub content: String,
}

fn main() {
    let post = Post { id: Auto::Set(1), title: "Hello".into(), body: "Text".into() };
    let out = PostSerializer::from_model(&post).to_value();
    assert_eq!(out, json!({"id": 1, "title": "Hello", "content": "Text"}));

    let bad = PostSerializer::from_writable_json(&json!({"title": "x", "content": "y"})).unwrap();
    assert!(bad.validate().is_err()); // the title is too short
}
```

Use it in a ViewSet: `.serializer::<PostSerializer>()`.

## Options

- Field: `read_only`, `write_only`, `source = "x"`, `skip`, `method = "fn"`, `nested`, `many = Child`, `slug = "name"`, `requires_perm = "codename"`.
- `computed_batch = "fn"`: one call for the whole page, so a count per row costs one query, not fifty.
- `many(writable)`: the body holds the keys of the linked many-to-many rows, and a ViewSet stores them.
- Checks: `min_length`, `max_length`, `min`, `max`, `validate = "fn"`. Without them the model's own limits count.
- Lists: `PostSerializer::many_to_value(&posts)`.

## Errors

- `FormErrors`: field name to messages. A ViewSet sends it as 422 `validation_failed`.

## Traps

- It needs three derives: `Serializer`, `serde::Deserialize`, `Default`.
- A `nested` field needs the related row loaded: add `.select_related(..)`.
- `write_only` does not hash. Hash a password yourself before `save`.
- `read_only` values in a body are ignored, not refused, unless the ViewSet has `strict_bodies(true)`.

## Full guide

[Serializers](https://github.com/ujeenet/rustango/blob/main/docs/serializers.md)
