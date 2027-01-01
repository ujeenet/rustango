//! ViewSet → OpenAPI: auto-generate path items for the routes a [`ViewSet`]
//! mounts: CRUD, bulk delete and its extra actions.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::api::openapi::{OpenApiSpec, Schema};
//! use rustango::api::serializer::ModelSerializer;
//! use rustango::api::viewset::ViewSet;
//!
//! let posts_vs = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
//!     .filter_fields(&["author_id"])
//!     .search_fields(&["title", "body"]);
//!
//! let mut spec = OpenApiSpec::new("Blog API", "1.0")
//!     .add_schema("Post", PostSerializer::openapi_schema());
//!
//! for (path, item) in posts_vs.openapi_paths("/api/posts", "Post") {
//!     spec = spec.add_path(path, item);
//! }
//! ```

use crate::api::openapi::{
    MediaType, OpenApiSchema as _, Operation, Parameter, PathItem, RequestBody, Response, Schema,
};
use crate::sql;
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use serde_json::Value;
use std::mem;

use super::{Bodies, PaginationStyle, ViewSet, WriteAction};
use crate::core::{ArrayElem, FieldType, WriteKind};
use crate::forms::{absent_is_missing, absent_takes_default, Encoding};
use crate::http::error_format::ErrorFormat;

/// A write that hits a unique key answers 409 (`write_failure`).
fn conflict() -> Response {
    Response::new("conflicts with an existing row")
}

/// `ApiError::database` on a deadlock, a lock timeout or no free connection.
fn try_again() -> Response {
    Response::new("lost a conflict with another write; send it again after `Retry-After` seconds")
}

/// `update_inner` answers 204 when the committed row no longer matches the caller's scope.
fn moved_out_of_scope() -> Response {
    Response::new("updated; the row is now outside your scope")
}

/// The types `extract_create_body` reads: JSON, and urlencoded with `accept_forms`.
fn write_body(schema: Schema, bodies: Bodies) -> RequestBody {
    match bodies {
        Bodies::Json => RequestBody::json(schema),
        Bodies::JsonOrForm => RequestBody::json(schema.clone())
            .and_content("application/x-www-form-urlencoded", schema),
    }
}

/// `BodyError::UnsupportedMediaType`.
fn unsupported_body() -> Response {
    Response::new("request body is not a content type this endpoint reads")
}

/// `BodyError::Bad` and a field value that does not parse.
fn malformed_body() -> Response {
    Response::new("malformed body or a value that does not parse")
}

/// A serializer or field-rule refusal (`validation_failed`).
fn validation_failed() -> Response {
    Response::new("validation failed; `details` maps each field to its errors")
}

/// A path pk that does not parse as the key's type (`parse_pk_or_400`).
fn malformed_pk() -> Response {
    Response::new("malformed primary key")
}

/// `extract_create_body`'s cap, or an outer body limit.
fn body_too_large() -> Response {
    Response::new("request body too large")
}

/// `run_list` refuses an unknown lookup, a bad value, an oversized IN list or a bad cursor.
fn bad_list_criteria() -> Response {
    Response::new("bad filter lookup or value, IN list too long, invalid cursor, or too many rows")
}

/// What `ApiError::to_json` renders.
fn error_body() -> Schema {
    Schema::object()
        .property("error", Schema::string())
        .property("message", Schema::string())
        .property("status", Schema::integer())
        .property("details", Schema::default())
        .required(["error", "message", "status"])
}

/// What an `ApiError` is under `ErrorFormat::ProblemDetails`.
fn problem_body() -> Schema {
    Schema::object()
        .property("type", Schema::string())
        .property("title", Schema::string())
        .property("status", Schema::integer())
        .property("detail", Schema::string())
        .property("instance", Schema::string())
        .property("details", Schema::default())
        .required(["type", "title", "status"])
}

/// Which write a request schema describes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
    Create,
    Replace,
    /// Every key optional.
    Patch,
}

impl ViewSet {
    /// Generate the OpenAPI path items for this viewset.
    ///
    /// Returns `(path, PathItem)` pairs for the collection (`/{prefix}`) and
    /// the item (`/{prefix}/{pk}`) routes. Skips create/update/destroy when
    /// `read_only()` was called, and any action left out by `without()`.
    ///
    /// With a [`Self::list_serializer`] of its own, list rows reference
    /// `<item_schema_ref>List`; [`Self::openapi_schemas`] gives both schemas.
    ///
    /// `item_schema_ref` is the name of the schema you registered in the
    /// spec's `components.schemas` (typically the model name, e.g. `"Post"`).
    /// Responses reference it. Request bodies are inlined from the
    /// fields the ViewSet writes, so `Auto` ids and read-only fields are
    /// left out, and a PATCH body requires nothing. Also left out: the key of a
    /// nested ViewSet's parent and a filter backend's
    /// [`pinned_fields`](super::ViewSetFilter::pinned_fields).
    #[must_use]
    pub fn openapi_paths(&self, prefix: &str, item_schema_ref: &str) -> Vec<(String, PathItem)> {
        let prefix = prefix.trim_end_matches('/').to_owned();
        let collection_path = prefix.clone();
        let item_path = format!("{prefix}/{{{}}}", self.pk_param_name());
        let tag = item_schema_ref.to_owned();
        let mut paths = if self.item.is_singleton() {
            vec![(
                collection_path.clone(),
                self.item_path_item(&tag, item_schema_ref),
            )]
        } else {
            let collection = self.collection_path_item(&tag, item_schema_ref);
            let item = self.item_path_item(&tag, item_schema_ref);
            vec![
                (collection_path.clone(), collection),
                (item_path.clone(), item),
            ]
        };
        let own = paths.len();
        paths.extend(self.action_path_items(&collection_path, &item_path, &tag));
        if let Some(parent) = self.parent_param(&prefix) {
            for (_, item) in &mut paths {
                *item = mem::take(item).parameter(parent.clone());
                self.document_parent_check(item);
            }
        }
        for (i, (_, item)) in paths.iter_mut().enumerate() {
            self.document_error_bodies(item, i >= own);
        }
        paths
    }

    /// Give each error response the body the framework answers with. Of an
    /// action only the gate's: the others may come from its handler.
    fn document_error_bodies(&self, item: &mut PathItem, action: bool) {
        let (content_type, schema) = match self.openapi_errors {
            ErrorFormat::Rustango => ("application/json", error_body()),
            ErrorFormat::ProblemDetails => ("application/problem+json", problem_body()),
            ErrorFormat::Custom(_) => return,
        };
        for op in item.operations_mut() {
            for (status, response) in &mut op.responses {
                let ours = match action {
                    true => matches!(status.as_str(), "401" | "403" | "429"),
                    false => status.starts_with(['4', '5']),
                };
                if ours {
                    let media = MediaType::new(schema.clone());
                    *response = response.clone().content(content_type, media);
                }
            }
        }
    }

    /// One path item per action path, its methods documented as `enter` gates them.
    fn action_path_items(
        &self,
        collection: &str,
        item: &str,
        tag: &str,
    ) -> Vec<(String, PathItem)> {
        let mut out: Vec<(String, PathItem)> = Vec::new();
        for a in &self.actions {
            let path = a.path(self, collection, item);
            let r = &a.route;
            // An id is unique in the document: a name on several methods adds them.
            let shared = self
                .actions
                .iter()
                .filter(|b| b.route.name == r.name)
                .count()
                > 1;
            let method = match shared {
                true => format!("{}_", r.method.as_str().to_ascii_lowercase()),
                false => String::new(),
            };
            let mut op = Operation::new()
                .summary(format!("{} {tag}", r.name))
                .operation_id(format!("{method}{}_{}", snake(&r.name), snake(tag)))
                .tag(tag)
                .response("400", malformed_body());
            op = match r.response {
                Some(schema) => op.response("200", Response::new("done").json_content(schema())),
                None => op.response("200", Response::new("done")),
            };
            if let Some(schema) = r.request {
                op = op.request_body(RequestBody::json(schema()));
            }
            let detail = a.kind == super::actions::Kind::Detail;
            if detail {
                op = op.response("404", Response::new("not found"));
            }
            let (need, base) = a.needs(self);
            let need = if need.is_empty() {
                base.unwrap_or(need)
            } else {
                need
            };
            let op = self.gated(op, need, &a.label());
            let at = match out.iter().position(|(p, _)| *p == path) {
                Some(i) => i,
                None => {
                    let mut p = PathItem::new();
                    if detail && !self.item.is_singleton() {
                        p = p.parameter(self.pk_path_param());
                    }
                    out.push((path, p));
                    out.len() - 1
                }
            };
            let p = mem::take(&mut out[at].1);
            out[at].1 = match r.method.as_str() {
                "GET" => p.get(op),
                "POST" => p.post(op),
                "PUT" => p.put(op),
                "PATCH" => p.patch(op),
                _ => p.delete(op),
            };
        }
        out
    }

    /// The name and schema of each shape the serializers render, to register
    /// with `OpenApiSpec::add_schema` beside [`Self::openapi_paths`]. One
    /// entry when the list and the detail share a serializer; none for a
    /// hand-written one, whose shape only you know.
    ///
    /// ```no_run
    /// # use rustango::api::openapi::OpenApiSpec;
    /// # use rustango::api::viewset::ViewSet;
    /// # use rustango::core::Model as _;
    /// # #[derive(rustango::Model)] #[rustango(table = "post")]
    /// # pub struct Post { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64> }
    /// # fn main() {
    /// # let posts_vs = ViewSet::for_model(Post::SCHEMA, &["id"]);
    /// let mut spec = OpenApiSpec::new("Blog API", "1.0");
    /// for (name, schema) in posts_vs.openapi_schemas("Post") {
    ///     spec = spec.add_schema(name, schema); // "Post", then "PostList"
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn openapi_schemas(&self, item_schema_ref: &str) -> Vec<(String, Schema)> {
        let list_ref = self.list_ref(item_schema_ref);
        let item = self.serializers.retrieve().and_then(|b| b.shape());
        let list = self
            .serializers
            .list()
            .filter(|_| list_ref != item_schema_ref)
            .and_then(|b| b.shape());
        item.map(|s| (item_schema_ref.to_owned(), s))
            .into_iter()
            .chain(list.map(|s| (list_ref, s)))
            .collect()
    }

    /// The schema name of a list row: its own when a list renders differently.
    fn list_ref(&self, item_ref: &str) -> String {
        let name = |b: Option<&super::Bridged>| b.map(|b| b.type_name());
        if name(self.serializers.list()) == name(self.serializers.retrieve()) {
            item_ref.to_owned()
        } else {
            format!("{item_ref}List")
        }
    }

    fn collection_path_item(&self, tag: &str, item_ref: &str) -> PathItem {
        let mut p = PathItem::new();

        // -------- list (GET)
        let mut list_op = Operation::new()
            .summary(format!("List {tag}"))
            .operation_id(format!("list_{}", snake(tag)))
            .tag(tag)
            .response(
                "200",
                Response::new("paginated list").json_content(self.list_response_schema(item_ref)),
            );
        for param in self.list_query_params() {
            list_op = list_op.parameter(param);
        }
        if self.list_can_refuse() {
            list_op = list_op.response("400", bad_list_criteria());
        }
        p = p.get(self.gated(list_op, self.perms.list_need(), "list"));

        // -------- create (POST)
        if self.mounts(WriteAction::Create) {
            // The schemas stay one row, so clients built from the spec keep
            // working; the bulk array form is described in prose.
            let body = write_body(self.request_schema(Body::Create), self.bodies);
            let created = self.written_row_schema(item_ref);
            let create_op = Operation::new()
                .summary(format!("Create {tag}"))
                .description(format!(
                    "A JSON array of these bodies creates up to {} rows in one transaction \
                     and answers an array of rows in the same order, `null` for a row \
                     outside your scope.",
                    self.max_bulk_create
                ))
                .operation_id(format!("create_{}", snake(tag)))
                .tag(tag)
                .request_body(body)
                .response(
                    "201",
                    // `create_one` answers a bare 201 when the read-back is scoped out;
                    // `fetch_many_by_pk_scoped` puts `null` in that row's place.
                    Response::new(
                        "created; empty body when the new row is outside your scope, \
                         and `null` for each such row of a bulk create. A caller \
                         without the retrieve permission gets only the key",
                    )
                    .json_content(created),
                )
                .response("400", malformed_body())
                .response("409", conflict())
                .response("503", try_again())
                .response(
                    "413",
                    Response::new(format!(
                        "request body too large, or a bulk create over {} rows or over \
                         the create throttle",
                        self.max_bulk_create
                    )),
                )
                .response("415", unsupported_body())
                .response("422", validation_failed());
            p = p.post(self.gated(create_op, self.perms.create_need(), "create"));
        }

        // -------- bulk delete (DELETE)
        if self.bulk_destroys() {
            let key = self.key_field().map_or("id", |f| f.name);
            let max = self.bulk_destroy.unwrap_or_default();
            let keys = Schema::array_of(Schema::string());
            let skipped = Schema::object()
                .property("deleted", keys.clone())
                .property("missing", keys)
                .required(["deleted", "missing"]);
            let op = Operation::new()
                .summary(format!("Delete many {tag}"))
                .description(format!(
                    "Up to {max} keys in `{key}__in=a,b`, or as a JSON array body. All rows \
                     or none: a missing or hidden key is a 404 unless the app skips it."
                ))
                .operation_id(format!("bulk_destroy_{}", snake(tag)))
                .tag(tag)
                .parameter(Parameter::query(format!("{key}__in"), Schema::string()))
                .response("204", Response::new("all deleted"))
                .response(
                    "200",
                    Response::new("the rows found deleted; the missing keys skipped")
                        .json_content(self.enveloped(skipped)),
                )
                .response(
                    "400",
                    Response::new("no keys, too many, or another parameter"),
                )
                .response("404", Response::new("a key names no row you reach"))
                .response("409", Response::new("still referenced by other rows"))
                .response("503", try_again())
                .response(
                    "413",
                    Response::new("more keys than the destroy throttle allows"),
                );
            p = p.delete(self.gated(op, self.perms.destroy_need(), "destroy"));
        }

        // -------- query (QUERY, RFC 10008)
        //
        // Gated exactly as the route is (`viewset/mod.rs` mounts
        // `handle_query` under `admin`, because the routing shim
        // lives in the admin-gated `http_query`). Emitting this
        // unconditionally would advertise an operation a
        // `tenancy`-only build does not serve — the inverse of the
        // bug being fixed.
        //
        // The ViewSet serves QUERY, so the spec must list it, or generated
        // SDKs, gateways and contract tests are blind to it.
        #[cfg(feature = "admin")]
        if self.openapi_query {
            // `parse_query_body_params` collapses the body to
            // `HashMap<String, String>` — scalars stringified, arrays
            // comma-joined — so every criterion is a string whatever
            // the GET parameter's type is.
            let mut criteria = Schema::object();
            for param in self.list_query_params() {
                criteria = criteria.property(param.name.clone(), Schema::string());
            }
            let query_op = Operation::new()
                .summary(format!("Query {tag}"))
                .description(
                    "Same filtered list as GET, with the criteria in the body instead \
                     of the querystring — for filters too long or too structured for a \
                     URL. Values are read as strings: a JSON array is comma-joined, so \
                     `{\"status__in\": [\"a\", \"b\"]}` matches `?status__in=a,b`.",
                )
                .operation_id(format!("query_{}", snake(tag)))
                .tag(tag)
                .request_body(
                    RequestBody::json(criteria.clone())
                        .and_content("application/x-www-form-urlencoded", criteria)
                        .description("Filter criteria. An empty body lists everything."),
                )
                .response(
                    "200",
                    Response::new("paginated list")
                        .json_content(self.list_response_schema(item_ref)),
                )
                .response(
                    "400",
                    Response::new("malformed urlencoded body, bad filter value or invalid cursor"),
                )
                .response("413", Response::new("body larger than 1 MiB"))
                .response(
                    "415",
                    Response::new("content type is neither JSON nor urlencoded"),
                )
                .response(
                    "422",
                    Response::new("body is not a JSON object of criteria"),
                );
            p = p.query(self.gated(query_op, self.perms.list_need(), "list"));
        }

        p
    }

    fn item_path_item(&self, tag: &str, item_ref: &str) -> PathItem {
        let mut p = PathItem::new();
        if !self.item.is_singleton() {
            p = p.parameter(self.pk_path_param());
        }

        // -------- retrieve (GET)
        let mut retrieve_op = Operation::new()
            .summary(format!("Retrieve {tag}"))
            .operation_id(format!("retrieve_{}", snake(tag)))
            .tag(tag)
            .response(
                "200",
                Response::new("found").json_content(self.enveloped(Schema::ref_(item_ref))),
            )
            .response("404", Response::new("not found"));
        if self.pk_can_be_malformed() {
            retrieve_op = retrieve_op.response("400", malformed_pk());
        }
        p = p.get(self.gated(retrieve_op, self.perms.retrieve_need(), "retrieve"));
        // PUT/PATCH share one 400 for the path pk and the body.
        let bad_write = if self.pk_can_be_malformed() {
            Response::new("malformed primary key or body, or a value that does not parse")
        } else {
            malformed_body()
        };

        if self.mounts(WriteAction::Update) {
            let mut update_op = Operation::new()
                .summary(format!("Replace {tag}"))
                .operation_id(format!("update_{}", snake(tag)))
                .tag(tag)
                .request_body(write_body(self.request_schema(Body::Replace), self.bodies))
                .response(
                    "200",
                    Response::new("updated").json_content(self.written_row_schema(item_ref)),
                )
                .response("204", moved_out_of_scope())
                .response("400", bad_write.clone())
                .response("404", Response::new("not found"))
                .response("409", conflict())
                .response("503", try_again())
                .response("413", body_too_large())
                .response("415", unsupported_body())
                .response("422", validation_failed());
            if self.item.upserts() {
                let created = Response::new("created at this URL; needs the create codename")
                    .json_content(self.written_row_schema(item_ref));
                update_op = update_op.response("201", created);
            }
            p = p.put(self.gated(update_op, self.perms.update_need(), "update"));

            let patch_op = Operation::new()
                .summary(format!("Partially update {tag}"))
                .operation_id(format!("partial_update_{}", snake(tag)))
                .tag(tag)
                .request_body(write_body(self.request_schema(Body::Patch), self.bodies))
                .response(
                    "200",
                    Response::new("updated").json_content(self.written_row_schema(item_ref)),
                )
                .response("204", moved_out_of_scope())
                .response("400", bad_write)
                .response("404", Response::new("not found"))
                .response("409", conflict())
                .response("503", try_again())
                .response("413", body_too_large())
                .response("415", unsupported_body())
                .response("422", validation_failed());
            p = p.patch(self.gated(patch_op, self.perms.update_need(), "update"));
        }

        if self.mounts(WriteAction::Destroy) {
            let mut destroy_op = Operation::new()
                .summary(format!("Delete {tag}"))
                .operation_id(format!("destroy_{}", snake(tag)))
                .tag(tag)
                .response("204", Response::new("deleted"))
                .response("404", Response::new("not found"))
                .response("409", Response::new("still referenced by other rows"))
                .response("503", try_again());
            if self.pk_can_be_malformed() {
                destroy_op = destroy_op.response("400", malformed_pk());
            }
            p = p.delete(self.gated(destroy_op, self.perms.destroy_need(), "destroy"));
        }

        p
    }

    /// What `enter()` answers before the handler: 401/403 from the
    /// action's codenames, 429 from its throttle.
    pub(super) fn gated(
        &self,
        mut op: Operation,
        need: crate::auth::access::Need<'_>,
        action: &str,
    ) -> Operation {
        if !need.is_empty() {
            // Without tenancy there is no principal, so `check_perm` only denies.
            #[cfg(feature = "tenancy")]
            {
                op = op.response("401", Response::new("authentication required"));
            }
            op = op.response("403", Response::new("permission denied"));
        }
        if self.throttle_rule(action).is_some() {
            op = op.response(
                "429",
                Response::new("throttled; retry after `Retry-After` seconds")
                    .header("Retry-After", Schema::integer()),
            );
        }
        op
    }

    /// A write's body: the row, or only its key for a caller who may not
    /// retrieve (`ReadBack::for_write`).
    fn written_row_schema(&self, item_ref: &str) -> Schema {
        let item = Schema::ref_(item_ref);
        let Some(pk) = self
            .schema
            .primary_key()
            .filter(|_| !self.perms.retrieve_need().is_empty())
        else {
            return self.enveloped(item);
        };
        let key_only = Schema::object()
            .property(pk.name, field_type_to_schema(pk.ty))
            .required([pk.name]);
        self.enveloped(Schema {
            any_of: vec![item, key_only],
            ..Schema::default()
        })
    }

    /// `parse_pk_string` takes any text for a `String` key.
    fn pk_can_be_malformed(&self) -> bool {
        !self.item.is_singleton() && self.key_field().is_some_and(|f| f.ty != FieldType::String)
    }

    /// The body a write accepts, from the same field set the handlers
    /// read: no server-set columns, `required` only where absence is a 400.
    fn request_schema(&self, body: Body) -> Schema {
        let kind = match body {
            Body::Create => WriteKind::Insert,
            Body::Replace | Body::Patch => WriteKind::Update,
        };
        let bridge = self.serializers.write(kind);
        // The serializer's limits and the column's are both checked: the tighter one is true.
        let shape = bridge.and_then(|b| b.shape());
        let mut s = Schema::object();
        let mut required = Vec::new();
        for f in self.body_fields(kind) {
            if !f.accepts_input(kind) || self.is_pinned(f.name) {
                continue;
            }
            let key = self.body_key(f.name, kind);
            let mut prop = field_to_schema(f);
            if let Some(own) = shape.as_ref().and_then(|s| s.properties.get(key)) {
                prop.min_length = tighter(own.min_length, prop.min_length, |a, b| a > b);
                prop.max_length = tighter(own.max_length, prop.max_length, |a, b| a < b);
                prop.minimum = tighter(own.minimum, prop.minimum, |a, b| a > b);
                prop.maximum = tighter(own.maximum, prop.maximum, |a, b| a < b);
            }
            s = s.property(key, if f.nullable { prop.nullable() } else { prop });
            let defaulted = body == Body::Create && absent_takes_default(f, Encoding::Json);
            if body != Body::Patch && absent_is_missing(f) && !defaulted {
                required.push(key);
            }
        }
        // Never required: a body without the key changes no link.
        for link in bridge.map_or(&[][..], |b| b.link_fields()) {
            s = s.property(link.key, Schema::array_of(field_type_to_schema(link.ty)));
        }
        s.required(required)
    }

    fn pk_path_param(&self) -> Parameter {
        let pk_field = self.key_field();
        let schema = pk_field.map_or_else(Schema::integer, |f| field_type_to_schema(f.ty));
        let name = pk_field.map_or("pk", |f| f.name);
        if self.item.lookup().is_some() {
            return Parameter::path(self.pk_param_name(), schema)
                .description(format!("Lookup field ({name})"));
        }
        // The parameter must be spelled the same as the route capture, which
        // `ViewSet::pk_param` can rename — otherwise the generated
        // spec documents a path variable the server never binds.
        Parameter::path(self.pk_param_name(), schema).description(format!("Primary key ({name})"))
    }

    fn list_query_params(&self) -> Vec<Parameter> {
        let mut out = Vec::new();
        let unpaged = self.unpaged.is_some();
        // `run_list` clamps to `max_page_size` rather than refusing, so no `maximum`.
        let cap = self.max_page_size;
        let default = self.default_page_size.clamp(1, cap);
        let page_size = || {
            Parameter::query(self.page_size_param.as_str(), Schema::int32()).description(format!(
                "Items per page (default {default}; values above {cap} are clamped to {cap})"
            ))
        };
        // Pagination params
        match self.pagination {
            _ if unpaged => {}
            PaginationStyle::PageNumber => {
                out.push(
                    Parameter::query("page", Schema::int32()).description("1-based page number"),
                );
                out.push(page_size());
            }
            PaginationStyle::Cursor { .. } => {
                out.push(
                    Parameter::query("cursor", Schema::string())
                        .description("Opaque token from the previous response's `next` field"),
                );
                out.push(page_size());
            }
            PaginationStyle::LimitOffset => {
                out.push(
                    Parameter::query("limit", Schema::int32()).description(format!(
                        "Items to return (default {default}; values above {cap} are \
                         clamped to {cap})"
                    )),
                );
                out.push(
                    Parameter::query("offset", Schema::int32())
                        .description("Rows to skip before the window"),
                );
            }
        }
        // Search
        if !self.search_fields.is_empty() {
            out.push(
                Parameter::query("search", Schema::string()).description(format!(
                    "Full-text search across: {}",
                    self.search_fields.join(", ")
                )),
            );
        }
        // Ordering: `run_list` always reads it from the same allow-list;
        // cursor pages always sort by the cursor column.
        let allowed: Vec<String> = self
            .ordering_allowlist()
            .into_iter()
            .filter(|n| self.schema.field(n).is_some())
            .collect();
        let cursor = matches!(self.pagination, PaginationStyle::Cursor { .. });
        if !cursor && !allowed.is_empty() {
            out.push(
                Parameter::query("ordering", Schema::string()).description(format!(
                    "Comma-separated field names from: {}. Prefix `-` for DESC. \
                     Unknown / off-whitelist names are silently dropped.",
                    allowed.join(", "),
                )),
            );
        }
        // One filter param per filter_field. The `__`-suffixed lookups
        // are not listed as separate params — the description names
        // them instead.
        for f in &self.filter_fields {
            let field_schema = self
                .schema
                .field(f)
                .map_or_else(Schema::string, field_to_schema);
            out.push(
                Parameter::query(f.clone(), field_schema).description(format!(
                    "Exact filter. Lookups: `{f}__iexact`, `__gt`, `__gte`, `__lt`, \
                         `__lte`, `__ne`, `__in`, `__not_in`, `__range`, `__contains`, \
                         `__icontains`, `__startswith`, `__istartswith`, `__endswith`, \
                         `__iendswith`, `__isnull`, and date parts (`__year`, \
                         `__date__gte`, ...). An unknown lookup or bad value is a 400."
                )),
            );
        }
        out
    }

    /// What can make a GET list a 400: a filter or cursor token, a deep
    /// offset, a `view` hook's scan cap, or a NUL in `search`.
    fn list_can_refuse(&self) -> bool {
        !self.filter_fields.is_empty()
            || self.unpaged.is_some()
            || matches!(self.pagination, PaginationStyle::Cursor { .. })
            || self.max_offset > 0
            || !self.search_fields.is_empty()
            || self.hooks.any(self.schema.table, "view")
    }

    /// A total the list leaves `null` when `count(false)`.
    fn total_schema(&self, schema: Schema) -> Schema {
        if self.count {
            schema
        } else {
            schema.nullable()
        }
    }

    fn list_response_schema(&self, item_ref: &str) -> Schema {
        let items = Schema::array_of(Schema::ref_(&self.list_ref(item_ref)));
        if self.unpaged.is_some() {
            return self.enveloped(
                Schema::object()
                    .property("count", Schema::integer())
                    .property("results", items)
                    .required(["count", "results"]),
            );
        }
        self.enveloped(match self.pagination {
            PaginationStyle::PageNumber => Schema::object()
                .property("count", self.total_schema(Schema::integer()))
                .property("page", Schema::int32())
                .property("page_size", Schema::int32())
                .property("last_page", self.total_schema(Schema::int32()))
                .property("results", items)
                .required(["count", "page", "page_size", "last_page", "results"]),
            PaginationStyle::Cursor { .. } => Schema::object()
                .property("page_size", Schema::int32())
                .property("next", Schema::string().nullable())
                .property("results", items)
                .required(["page_size", "results"]),
            PaginationStyle::LimitOffset => Schema::object()
                .property("count", self.total_schema(Schema::integer()))
                .property("limit", Schema::int32())
                .property("offset", Schema::int32())
                .property("results", items)
                .required(["count", "limit", "offset", "results"]),
        })
    }

    /// What [`ViewSet::success`] makes of a body with schema `body`.
    fn enveloped(&self, body: Schema) -> Schema {
        match &self.envelope {
            Some(envelope) => envelope.schema(body),
            None => body,
        }
    }
}

/// The stricter of two limits, where `stricter(a, b)` says `a` is.
fn tighter<T: Copy>(a: Option<T>, b: Option<T>, stricter: fn(T, T) -> bool) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if stricter(a, b) { a } else { b }),
        _ => a.or(b),
    }
}

/// The type schema plus the limits a write enforces (422 otherwise).
fn field_to_schema(f: &crate::core::FieldSchema) -> Schema {
    field_type_to_schema(f.ty).field_limits(Some(f), None, None, None, None)
}

/// The schema of the Rust type a column of type `t` maps to, except where a
/// ViewSet reads and writes another form.
pub(super) fn field_type_to_schema(t: FieldType) -> Schema {
    match t {
        FieldType::I16 => {
            // JSON Schema has no `int16`. Render as `int32` and clamp
            // via min/max so the schema still describes the actual
            // bounds Postgres / MySQL enforce.
            let mut s = i16::openapi_schema();
            s.minimum = Some(f64::from(i16::MIN));
            s.maximum = Some(f64::from(i16::MAX));
            s
        }
        FieldType::I32 => i32::openapi_schema(),
        FieldType::I64 => i64::openapi_schema(),
        FieldType::F32 => f32::openapi_schema(),
        FieldType::F64 => f64::openapi_schema(),
        FieldType::Bool => bool::openapi_schema(),
        FieldType::String => String::openapi_schema(),
        FieldType::DateTime => DateTime::<Utc>::openapi_schema(),
        FieldType::Date => NaiveDate::openapi_schema(),
        FieldType::Time => NaiveTime::openapi_schema(),
        FieldType::Uuid => uuid::Uuid::openapi_schema(),
        FieldType::Json => Value::openapi_schema(),
        FieldType::Decimal => Decimal::openapi_schema(),
        // Forms read and `row_to_json` writes hex; `Schema::binary` would say base64.
        FieldType::Binary => {
            let mut s = Schema::string().description("hex-encoded bytes, even length");
            s.format = Some("hex".into());
            s
        }
        FieldType::Array(ArrayElem::Text) => Vec::<String>::openapi_schema(),
        FieldType::Array(ArrayElem::Int) => Vec::<i32>::openapi_schema(),
        FieldType::Array(ArrayElem::BigInt) => Vec::<i64>::openapi_schema(),
        // PG range column: serialized as a range-literal string
        // (`"[1,10)"`), so a `string` schema is the honest shape.
        FieldType::Range(_) => Schema::string(),
        FieldType::HStore => sql::HStore::openapi_schema(),
        FieldType::Vector(_) => sql::Vector::openapi_schema(),
        FieldType::Geometry(_) => sql::Point::openapi_schema(),
    }
}

/// "PostThing" → "post_thing"; "post" → "post".
fn snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "admin")]
    use crate::api::openapi::OpenApiSpec;
    use crate::api::viewset::ViewSetPerms;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::OnceLock;

    use super::*;
    use crate::core::{FieldSchema, FieldType, ModelSchema};

    fn id_field() -> FieldSchema {
        FieldSchema {
            name: "id",
            column: "id",
            ty: FieldType::I64,
            nullable: false,
            primary_key: true,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: true,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    fn title_field() -> FieldSchema {
        FieldSchema {
            name: "title",
            column: "title",
            ty: FieldType::String,
            nullable: false,
            primary_key: false,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    fn author_id_field() -> FieldSchema {
        FieldSchema {
            name: "author_id",
            column: "author_id",
            ty: FieldType::I64,
            nullable: false,
            primary_key: false,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    fn schema() -> &'static ModelSchema {
        static FIELDS: &[FieldSchema] = &[
            FieldSchema {
                name: "id",
                column: "id",
                ty: FieldType::I64,
                nullable: false,
                primary_key: true,
                relation: None,
                max_length: None,
                min: None,
                max: None,
                default: None,
                auto: true,
                auto_now: false,
                unique: false,
                generated_as: None,
                help_text: None,
                choices: None,
                db_comment: None,
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            },
            FieldSchema {
                name: "title",
                column: "title",
                ty: FieldType::String,
                nullable: false,
                primary_key: false,
                relation: None,
                max_length: None,
                min: None,
                max: None,
                default: None,
                auto: false,
                auto_now: false,
                unique: false,
                generated_as: None,
                help_text: None,
                choices: None,
                db_comment: None,
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            },
            FieldSchema {
                name: "author_id",
                column: "author_id",
                ty: FieldType::I64,
                nullable: false,
                primary_key: false,
                relation: None,
                max_length: None,
                min: None,
                max: None,
                default: None,
                auto: false,
                auto_now: false,
                unique: false,
                generated_as: None,
                help_text: None,
                choices: None,
                db_comment: None,
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            },
        ];
        // Suppress unused warnings on field helpers if we keep them.
        let _ = (id_field(), title_field(), author_id_field());
        static MS: ModelSchema = ModelSchema {
            name: "Post",
            table: "posts",
            table_schema: None,
            shape: None,
            fields: FIELDS,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            audit_track: None,
            permissions: false,
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            m2m: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        };
        &MS
    }

    fn vs() -> ViewSet {
        ViewSet::for_model(schema(), &["id", "title", "author_id"])
            .filter_fields(&["author_id"])
            .search_fields(&["title"])
            .ordering(&[("id", true)])
    }

    #[test]
    fn paths_returns_collection_and_item_paths() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let names: Vec<&str> = paths.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, vec!["/api/posts", "/api/posts/{pk}"]);
    }

    #[test]
    fn collection_has_get_and_post_for_default_viewset() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let item = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        assert!(item.get.is_some(), "list");
        assert!(item.post.is_some(), "create");
    }

    #[test]
    fn read_only_omits_write_methods() {
        let vs = vs().read_only();
        let paths = vs.openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        assert!(coll.get.is_some());
        assert!(coll.post.is_none());
        let item = &paths
            .iter()
            .find(|(p, _)| p == "/api/posts/{pk}")
            .unwrap()
            .1;
        assert!(item.get.is_some());
        assert!(item.put.is_none());
        assert!(item.patch.is_none());
        assert!(item.delete.is_none());
    }

    #[test]
    fn list_response_paginated_shape() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let v = serde_json::to_value(coll.get.as_ref().unwrap()).unwrap();
        let resp = &v["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(resp["type"], "object");
        assert_eq!(resp["properties"]["count"]["type"], "integer");
        assert_eq!(resp["properties"]["results"]["type"], "array");
        assert_eq!(
            resp["properties"]["results"]["items"]["$ref"],
            "#/components/schemas/Post"
        );
    }

    #[test]
    fn cursor_pagination_changes_list_shape_and_params() {
        let vs = vs().cursor_pagination("id");
        let paths = vs.openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let v = serde_json::to_value(coll.get.as_ref().unwrap()).unwrap();
        // params should include `cursor`, not `page`
        let param_names: Vec<&str> = v["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert!(param_names.contains(&"cursor"));
        assert!(!param_names.contains(&"page"));
        // response: { page_size, next, results } — no count
        let resp = &v["responses"]["200"]["content"]["application/json"]["schema"];
        assert!(resp["properties"]["count"].is_null());
        assert_eq!(
            resp["properties"]["next"]["type"],
            json!(["string", "null"])
        );
    }

    #[test]
    fn pk_param_uses_primary_key_field_type() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let item = &paths
            .iter()
            .find(|(p, _)| p == "/api/posts/{pk}")
            .unwrap()
            .1;
        let v = serde_json::to_value(item).unwrap();
        let pk = &v["parameters"][0];
        assert_eq!(pk["name"], "pk");
        assert_eq!(pk["in"], "path");
        assert_eq!(pk["required"], true);
        assert_eq!(pk["schema"]["type"], "integer");
        assert_eq!(pk["schema"]["format"], "int64");
    }

    #[test]
    fn create_response_references_item_schema() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let v = serde_json::to_value(coll.post.as_ref().unwrap()).unwrap();
        assert_eq!(
            v["responses"]["201"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Post"
        );
    }

    /// The schemas stay one row; the bulk array form is in the description.
    #[test]
    fn create_documents_the_bulk_shape() {
        let paths = vs()
            .accept_forms()
            .max_bulk_create(50)
            .openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let v = serde_json::to_value(coll.post.as_ref().unwrap()).unwrap();
        let content = &v["requestBody"]["content"];
        assert!(
            content["application/json"]["schema"]["properties"].is_object(),
            "{v}"
        );
        assert_eq!(
            content["application/x-www-form-urlencoded"]["schema"],
            content["application/json"]["schema"]
        );
        assert_eq!(
            v["responses"]["201"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Post"
        );
        let about = v["description"].as_str().unwrap();
        assert!(
            about.contains("JSON array") && about.contains("50 rows"),
            "{about}"
        );
        let too_large = v["responses"]["413"]["description"].as_str().unwrap();
        assert!(too_large.contains("50 rows"), "{too_large}");
        for (name, op) in [("PUT", &paths[1].1.put), ("PATCH", &paths[1].1.patch)] {
            let v = serde_json::to_value(op.as_ref().unwrap()).unwrap();
            assert!(v["responses"]["413"].is_object(), "{name}: {v}");
        }
    }

    /// `parse_pk_or_400` refuses a pk that does not parse, on retrieve and DELETE too.
    #[test]
    fn item_reads_and_deletes_document_a_malformed_pk() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let item = &paths[1].1;
        for (name, op) in [("GET", &item.get), ("DELETE", &item.delete)] {
            let v = serde_json::to_value(op.as_ref().unwrap()).unwrap();
            assert_eq!(
                v["responses"]["400"]["description"], "malformed primary key",
                "{name}: {v}"
            );
        }
    }

    fn statuses(op: Option<&Operation>) -> Vec<String> {
        op.unwrap().responses.keys().cloned().collect()
    }

    /// `enter()` answers 401/403 for an action with codenames, 429 when throttled.
    #[test]
    fn gated_actions_document_what_enter_returns() {
        let has = |op, code: &str| statuses(op).iter().any(|s| s == code);
        let paths = vs().openapi_paths("/api/posts", "Post");
        for code in ["401", "403", "429"] {
            assert!(!has(paths[0].1.get.as_ref(), code), "ungated list: {code}");
        }

        let perms = ViewSetPerms {
            list: vec!["post.view".into()],
            ..Default::default()
        };
        let throttle = crate::api::viewset::ViewSetThrottle {
            destroy: Some(crate::api::viewset::ThrottleRule::new(5, 60)),
            ..Default::default()
        };
        let paths = vs()
            .permissions(perms)
            .throttle(throttle)
            .openapi_paths("/api/posts", "Post");
        let (coll, item) = (&paths[0].1, &paths[1].1);
        assert!(has(coll.get.as_ref(), "403"));
        assert_eq!(
            has(coll.get.as_ref(), "401"),
            cfg!(feature = "tenancy"),
            "401 needs a principal to authenticate"
        );
        assert!(!has(coll.post.as_ref(), "403"), "create has no codenames");
        assert!(!has(coll.get.as_ref(), "429"));
        let del = serde_json::to_value(item.delete.as_ref().unwrap()).unwrap();
        assert!(
            del["responses"]["429"]["headers"]["Retry-After"].is_object(),
            "{del}"
        );
        assert!(!has(item.get.as_ref(), "429"));
    }

    /// The one body schema of each error response of `item`, by status.
    fn error_contents(mut item: PathItem) -> Vec<(String, Value)> {
        item.operations_mut()
            .flat_map(|op| &op.responses)
            .filter(|(status, _)| status.starts_with(['4', '5']))
            .map(|(status, r)| (status.clone(), serde_json::to_value(&r.content).unwrap()))
            .collect()
    }

    /// Each error of the standard routes has the body of the app's format.
    #[test]
    fn errors_document_their_body() {
        let problem = vs().openapi_error_format(ErrorFormat::ProblemDetails);
        for (vs, content_type, code) in [
            (vs(), "application/json", "error"),
            (problem, "application/problem+json", "type"),
        ] {
            let mut seen = 0;
            for (path, item) in vs.openapi_paths("/api/posts", "Post") {
                for (status, content) in error_contents(item) {
                    let body = &content[content_type]["schema"];
                    assert!(body["properties"][code].is_object(), "{path} {status}");
                    assert_eq!(content.as_object().unwrap().len(), 1, "{path} {status}");
                    seen += 1;
                }
            }
            assert!(seen > 10, "{seen}");
        }
    }

    /// A custom format's shape is unknown, and so is what an action's handler
    /// answers; the gate before the handler is the framework's.
    #[test]
    fn an_unknown_error_body_is_not_described() {
        struct Plain;
        impl crate::http::error_format::ErrorRenderer for Plain {
            fn render(
                &self,
                err: &crate::http::api_errors::ApiError,
                _: &crate::http::error_format::ErrorContext<'_>,
            ) -> axum::response::Response {
                axum::response::IntoResponse::into_response(err.status())
            }
        }
        let custom = vs().openapi_error_format(ErrorFormat::custom(Plain));
        for (path, item) in custom.openapi_paths("/api/posts", "Post") {
            for (status, content) in error_contents(item) {
                assert_eq!(content, json!({}), "{path} {status}");
            }
        }
    }

    /// The schemas name every key the two formats send, and require no other.
    #[test]
    fn error_schemas_fit_what_is_sent() {
        use crate::http::{api_errors::ApiError, problem_details::ProblemDetails};
        let plain = ApiError::bad_request("no");
        let full = plain.clone().with_details(json!({"title": ["required"]}));
        for err in [plain, full] {
            let problem = ProblemDetails::from(err.clone()).with_instance("/api/posts");
            for (schema, sent) in [
                (error_body(), err.to_json()),
                (problem_body(), serde_json::to_value(problem).unwrap()),
            ] {
                let sent = sent.as_object().unwrap();
                for key in sent.keys() {
                    assert!(
                        schema.properties.contains_key(key),
                        "{key} is not described"
                    );
                }
                for key in &schema.required {
                    assert!(sent.contains_key(key), "{key} is not always sent");
                }
            }
        }
    }

    /// Create and update map a unique violation to 409.
    #[test]
    fn writes_list_the_conflict_response() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let item = &paths
            .iter()
            .find(|(p, _)| p == "/api/posts/{pk}")
            .unwrap()
            .1;
        for (name, op) in [
            ("POST", &coll.post),
            ("PUT", &item.put),
            ("PATCH", &item.patch),
        ] {
            let v = serde_json::to_value(op.as_ref().unwrap()).unwrap();
            assert!(v["responses"]["409"].is_object(), "{name}: {v}");
        }
        // DELETE refuses a row other rows still point at.
        let v = serde_json::to_value(item.delete.as_ref().unwrap()).unwrap();
        assert!(v["responses"]["409"].is_object(), "DELETE: {v}");
    }

    /// PUT/PATCH answer 400 and 204, and create a bare 201, as the handlers do.
    #[test]
    fn writes_list_every_status_the_handlers_return() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let item = &paths
            .iter()
            .find(|(p, _)| p == "/api/posts/{pk}")
            .unwrap()
            .1;
        for (name, op) in [("PUT", &item.put), ("PATCH", &item.patch)] {
            let v = serde_json::to_value(op.as_ref().unwrap()).unwrap();
            assert!(v["responses"]["400"].is_object(), "{name}: {v}");
            assert!(v["responses"]["204"].is_object(), "{name}: {v}");
            assert!(v["responses"]["204"]["content"].is_null(), "{name}: {v}");
        }
        let v = serde_json::to_value(coll.post.as_ref().unwrap()).unwrap();
        let created = v["responses"]["201"]["description"].as_str().unwrap();
        assert!(created.contains("empty body"), "{created}");
    }

    /// The one-row body; a create's JSON body also takes an array of them.
    fn body_schema(op: Option<&Operation>) -> Value {
        let v = serde_json::to_value(op.unwrap()).unwrap();
        let s = &v["requestBody"]["content"]["application/json"]["schema"];
        match s["anyOf"].get(0) {
            Some(one) => one.clone(),
            None => s.clone(),
        }
    }

    /// The item schema as a request body required the `Auto` id
    /// and made PATCH require every field.
    #[test]
    fn write_bodies_leave_out_the_auto_id_and_patch_requires_nothing() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let item = &paths
            .iter()
            .find(|(p, _)| p == "/api/posts/{pk}")
            .unwrap()
            .1;
        let fields = json!({"type": "object", "properties": {
            "title": {"type": "string"},
            "author_id": {"type": "integer", "format": "int64"},
        }});
        let mut full = fields.clone();
        full["required"] = json!(["title", "author_id"]);
        assert_eq!(body_schema(coll.post.as_ref()), full, "POST");
        assert_eq!(body_schema(item.put.as_ref()), full, "PUT");
        assert_eq!(body_schema(item.patch.as_ref()), fields, "PATCH");
    }

    /// A body cannot set the soft-delete column, so the schema must not offer it.
    #[test]
    fn write_bodies_leave_out_the_soft_delete_column() {
        static FIELDS: [FieldSchema; 2] = [title_const(), deleted_at_const()];
        static MS: OnceLock<ModelSchema> = OnceLock::new();
        let ms = MS.get_or_init(|| ModelSchema {
            fields: &FIELDS,
            soft_delete_column: Some("deleted_at"),
            ..schema().clone()
        });
        let paths = ViewSet::for_model(ms, &["title", "deleted_at"]).openapi_paths("/p", "P");
        let item = &paths.iter().find(|(p, _)| p == "/p/{pk}").unwrap().1;
        let body = body_schema(item.patch.as_ref());
        assert!(body["properties"]["title"].is_object());
        assert!(body["properties"].get("deleted_at").is_none(), "{body}");
    }

    #[derive(crate::TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
    #[text_enum(rename_all = "snake_case")]
    pub enum Stage {
        #[text_enum(alias = "new")]
        Draft,
        #[text_enum(rename = "on_air")]
        Live,
    }

    #[derive(crate::Model)]
    #[rustango(table = "oa_stage_doc")]
    pub struct StageDoc {
        #[rustango(primary_key)]
        pub id: crate::sql::Auto<i64>,
        #[rustango(text_enum, max_length = 8)]
        pub stage: Stage,
    }

    /// A `text_enum` field's `enum` is the enum's stored names, renames
    /// included and aliases left out.
    #[test]
    fn text_enum_field_lists_its_stored_names() {
        use crate::core::{Model as _, TextEnum};
        let paths = ViewSet::for_model(StageDoc::SCHEMA, &["stage"]).openapi_paths("/p", "P");
        let coll = &paths.iter().find(|(p, _)| p == "/p").unwrap().1;
        let body = body_schema(coll.post.as_ref());
        let want: Vec<_> = Stage::VARIANTS.iter().map(|(_, s, _)| *s).collect();
        assert_eq!(want, ["draft", "on_air"]);
        assert_eq!(body["properties"]["stage"]["enum"], json!(want), "{body}");
    }

    /// Choices, max_length and min/max reach the body and filter schemas.
    #[test]
    fn write_and_filter_schemas_carry_field_limits() {
        static FIELDS: [FieldSchema; 3] = [
            FieldSchema {
                name: "status",
                column: "status",
                nullable: true,
                max_length: Some(16),
                choices: Some(&[("draft", "Draft"), ("live", "Live")]),
                ..title_const()
            },
            FieldSchema {
                name: "rank",
                column: "rank",
                ty: FieldType::I32,
                min: Some(1),
                max: Some(5),
                ..title_const()
            },
            title_const(),
        ];
        static MS: OnceLock<ModelSchema> = OnceLock::new();
        let ms = MS.get_or_init(|| ModelSchema {
            fields: &FIELDS,
            ..schema().clone()
        });
        let paths = ViewSet::for_model(ms, &["status", "rank"])
            .filter_fields(&["status"])
            .openapi_paths("/p", "P");
        let coll = &paths.iter().find(|(p, _)| p == "/p").unwrap().1;
        let body = body_schema(coll.post.as_ref());
        let status = &body["properties"]["status"];
        assert_eq!(status["enum"], json!(["draft", "live", null]), "{body}");
        // `blank` lets a write send "" beside the choices.
        let blank = field_to_schema(&FieldSchema {
            blank: true,
            ..FIELDS[0]
        });
        assert_eq!(blank.enum_, [json!("draft"), json!("live"), json!("")]);
        assert_eq!(status["maxLength"], 16, "{body}");
        assert_eq!(body["properties"]["rank"]["minimum"], 1.0, "{body}");
        assert_eq!(body["properties"]["rank"]["maximum"], 5.0, "{body}");
        let list = list_op_of(coll);
        let p = param(&list, "status").expect("status param");
        assert_eq!(p["schema"]["enum"], json!(["draft", "live"]), "{p}");
    }

    fn list_op_of(item: &PathItem) -> Value {
        serde_json::to_value(item.get.as_ref().unwrap()).unwrap()
    }

    const fn title_const() -> FieldSchema {
        FieldSchema {
            name: "title",
            column: "title",
            ty: FieldType::String,
            nullable: false,
            primary_key: false,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    const fn deleted_at_const() -> FieldSchema {
        FieldSchema {
            name: "deleted_at",
            column: "deleted_at",
            ty: FieldType::DateTime,
            nullable: true,
            ..title_const()
        }
    }

    #[test]
    fn filter_fields_emit_query_parameters() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let v = serde_json::to_value(coll.get.as_ref().unwrap()).unwrap();
        let names: Vec<&str> = v["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"author_id"));
        assert!(names.contains(&"search"));
        assert!(names.contains(&"ordering"));
    }

    #[test]
    fn operation_ids_are_snake_cased_per_action() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        assert_eq!(
            coll.get.as_ref().unwrap().operation_id.as_deref(),
            Some("list_post")
        );
        assert_eq!(
            coll.post.as_ref().unwrap().operation_id.as_deref(),
            Some("create_post")
        );
    }

    #[test]
    fn snake_lowers_camelcase() {
        assert_eq!(snake("Post"), "post");
        assert_eq!(snake("PostThing"), "post_thing");
        assert_eq!(snake("HTTPRequest"), "h_t_t_p_request");
        assert_eq!(snake("post"), "post");
    }

    /// The ViewSet mounts QUERY, and a spec that omits it leaves
    /// generated clients unable to reach it.
    /// The default must stay 3.1.0-compatible: the QUERY operation is
    /// opt-in because emitting it forces the whole document to 3.2.0,
    /// which a 3.1-pinned generator rejects outright.
    #[cfg(feature = "admin")]
    #[test]
    fn the_query_operation_is_off_by_default() {
        let paths = vs().openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        assert!(
            coll.query.is_none(),
            "emitting this by default flips every ViewSet spec to 3.2.0 \
             without the caller asking — `getting_started_blog`'s own \
             openapi test caught exactly that",
        );

        let mut spec = OpenApiSpec::new("t", "1");
        for (path, item) in vs().openapi_paths("/api/posts", "Post") {
            spec = spec.add_path(path, item);
        }
        assert_eq!(
            spec.openapi, "3.1.0",
            "the default document must stay 3.1.0"
        );
    }

    #[cfg(feature = "admin")]
    #[test]
    fn the_collection_advertises_the_query_operation_it_serves() {
        let paths = vs().openapi_query(true).openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;

        let q = coll
            .query
            .as_ref()
            .expect("the collection serves QUERY, so the spec must carry it");
        assert_eq!(q.operation_id.as_deref(), Some("query_post"));

        // Both content types the handler accepts, or a generated
        // client picks one and the other 415s.
        let body = q.request_body.as_ref().expect("QUERY takes a body");
        assert!(
            body.content.contains_key("application/json"),
            "{:?}",
            body.content.keys()
        );
        assert!(
            body.content
                .contains_key("application/x-www-form-urlencoded"),
            "{:?}",
            body.content.keys(),
        );

        // The criteria object must carry the same names as the GET
        // querystring — that equivalence is the whole point of the
        // operation, and it is what drifts if a filter is added to
        // one path only.
        let props = &body.content["application/json"].schema.properties;
        for param in vs().list_query_params() {
            assert!(
                props.contains_key(&param.name),
                "`{}` is a GET query param but not a QUERY body criterion: {:?}",
                param.name,
                props.keys().collect::<Vec<_>>(),
            );
        }
        assert!(!props.is_empty(), "criteria schema must not be empty");
    }

    fn list_op(vs: &ViewSet) -> Value {
        let paths = vs.openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        serde_json::to_value(coll.get.as_ref().unwrap()).unwrap()
    }

    fn param<'a>(op: &'a Value, name: &str) -> Option<&'a Value> {
        op["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
    }

    /// The forms layer reads hex and `row_to_json` writes hex; `byte` means base64.
    #[test]
    fn binary_fields_are_documented_as_hex() {
        let v = serde_json::to_value(field_type_to_schema(FieldType::Binary)).unwrap();
        assert_eq!(v["type"], "string");
        assert_eq!(v["format"], "hex", "{v}");
    }

    /// The page cap is `max_page_size`, not a fixed 1000.
    #[test]
    fn page_size_params_name_the_configured_cap() {
        for (vs, name) in [
            (vs().max_page_size(250), "page_size"),
            (vs().max_page_size(250).cursor_pagination("id"), "page_size"),
            (vs().max_page_size(250).limit_offset_pagination(), "limit"),
        ] {
            let op = list_op(&vs);
            let desc = param(&op, name).unwrap()["description"].as_str().unwrap();
            assert!(
                desc.contains("250") && !desc.contains("1000"),
                "{name}: {desc}"
            );
        }
    }

    #[test]
    fn the_page_size_param_is_documented_under_its_name() {
        for vs in [vs(), vs().cursor_pagination("id")] {
            let op = list_op(&vs.page_size_param("per_page"));
            assert!(param(&op, "per_page").is_some(), "{op}");
            assert!(param(&op, "page_size").is_none(), "{op}");
        }
    }

    /// Every success body, and no error, is described inside the envelope.
    #[test]
    fn the_envelope_is_in_every_success_schema() {
        use crate::api::viewset::Envelope;
        let envelope = Envelope::new("data")
            .field("status", "success")
            .field("v", 2);
        let spec = |vs: &ViewSet| {
            let paths = vs.openapi_paths("/api/posts", "Post");
            paths
                .into_iter()
                .map(|(p, item)| (p, serde_json::to_value(item).unwrap()))
                .collect::<HashMap<_, _>>()
        };
        let body = |spec: &HashMap<String, Value>, path: &str, op: &str, code: &str| {
            spec[path][op]["responses"][code]["content"]["application/json"]["schema"].clone()
        };
        let (bare, wrapped) = (spec(&vs()), spec(&vs().envelope(envelope)));
        let item = "/api/posts/{pk}";
        for (path, op, code) in [
            ("/api/posts", "get", "200"),
            ("/api/posts", "post", "201"),
            (item, "get", "200"),
            (item, "put", "200"),
            (item, "patch", "200"),
        ] {
            let got = body(&wrapped, path, op, code);
            let inner = body(&bare, path, op, code);
            assert!(inner.is_object(), "{op} {path}");
            assert_eq!(got["properties"]["data"], inner, "{op} {path}");
            assert_eq!(
                got["properties"]["status"],
                json!({"type": "string", "enum": ["success"]})
            );
            assert_eq!(
                got["properties"]["v"],
                json!({"type": "integer", "enum": [2]})
            );
            assert_eq!(got["required"].as_array().unwrap().len(), 3);
            for (c, r) in wrapped[path][op]["responses"].as_object().unwrap() {
                let same = *r == bare[path][op]["responses"][c];
                assert!(c.as_str() == code || same, "{op} {c}");
            }
        }
    }

    /// Cursor pages always sort by the cursor column.
    #[test]
    fn cursor_pagination_lists_no_ordering_param() {
        let op = list_op(&vs().cursor_pagination("id"));
        assert!(param(&op, "ordering").is_none(), "{op}");
    }

    /// `run_list` honours `?ordering=` over the rendered fields with no config at all.
    #[test]
    fn ordering_is_listed_without_any_ordering_config() {
        let op = list_op(&ViewSet::for_model(schema(), &["id", "title"]));
        let desc = param(&op, "ordering").expect("ordering")["description"]
            .as_str()
            .unwrap();
        assert!(desc.contains("id, title"), "{desc}");
        let none = list_op(&ViewSet::for_model(schema(), &["id"]).ordering_fields(&[]));
        assert!(
            param(&none, "ordering").is_none(),
            "empty allow-list sorts nothing"
        );
    }

    /// A bad filter value or cursor is a 400, and so is a page past `max_offset`.
    #[test]
    fn list_documents_the_400_it_can_return() {
        assert!(list_op(&vs()).pointer("/responses/400").is_some());
        let plain = ViewSet::for_model(schema(), &["id"]).max_offset(0);
        assert!(list_op(&plain.clone().cursor_pagination("id"))
            .pointer("/responses/400")
            .is_some());
        assert!(list_op(&plain).pointer("/responses/400").is_none());
    }

    /// Writes take JSON, urlencoded too with `accept_forms`; another type
    /// is a 415 and a field-rule refusal is a 422.
    #[test]
    fn writes_document_their_body_types_and_422() {
        for forms in [false, true] {
            let vs = if forms { vs().accept_forms() } else { vs() };
            let paths = vs.openapi_paths("/api/posts", "Post");
            let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
            let item = &paths
                .iter()
                .find(|(p, _)| p == "/api/posts/{pk}")
                .unwrap()
                .1;
            for (name, op) in [
                ("POST", &coll.post),
                ("PUT", &item.put),
                ("PATCH", &item.patch),
            ] {
                let v = serde_json::to_value(op.as_ref().unwrap()).unwrap();
                let content = &v["requestBody"]["content"];
                let form = &content["application/x-www-form-urlencoded"]["schema"];
                if forms {
                    assert_eq!(form, &body_schema(op.as_ref()), "{name}: {v}");
                } else {
                    assert!(form.is_null(), "{name}: {v}");
                }
                assert!(v["responses"]["415"].is_object(), "{name}: {v}");
                assert!(v["responses"]["422"].is_object(), "{name}: {v}");
            }
        }
    }

    /// A malformed urlencoded QUERY body is a 400.
    #[cfg(feature = "admin")]
    #[test]
    fn the_query_operation_documents_400() {
        let paths = vs().openapi_query(true).openapi_paths("/api/posts", "Post");
        let coll = &paths.iter().find(|(p, _)| p == "/api/posts").unwrap().1;
        let v = serde_json::to_value(coll.query.as_ref().unwrap()).unwrap();
        assert!(v["responses"]["400"].is_object(), "{v}");
    }

    /// The spec version has to follow the operation, or tooling
    /// rejects a 3.1.0 document containing a `query` field.
    #[cfg(feature = "admin")]
    #[test]
    fn a_spec_carrying_the_query_operation_declares_3_2_0() {
        let paths = vs().openapi_query(true).openapi_paths("/api/posts", "Post");
        let mut spec = OpenApiSpec::new("t", "1");
        for (path, item) in paths {
            spec = spec.add_path(path, item);
        }
        assert_eq!(spec.openapi, "3.2.0");
    }

    fn op_json(op: &Option<Operation>) -> Value {
        serde_json::to_value(op.as_ref().unwrap()).unwrap()
    }

    /// `count(false)` answers `null` totals, so the spec says they may be.
    #[test]
    fn totals_are_nullable_when_counting_is_off() {
        let schema_of = |vs: ViewSet| {
            let paths = vs.openapi_paths("/api/posts", "Post");
            op_json(&paths[0].1.get)["responses"]["200"]["content"]["application/json"]["schema"]
                .clone()
        };
        let counted = schema_of(vs());
        assert_eq!(
            counted["properties"]["count"]["type"], "integer",
            "{counted}"
        );
        let off = schema_of(vs().count(false));
        for key in ["count", "last_page"] {
            let ty = off["properties"][key]["type"].to_string();
            assert!(ty.contains("null"), "{key}: {off}");
        }
        assert_eq!(off["properties"]["page"]["type"], "integer");
        let off = schema_of(vs().count(false).limit_offset_pagination());
        assert!(
            off["properties"]["count"]["type"]
                .to_string()
                .contains("null"),
            "{off}"
        );
    }

    /// A plain ViewSet can still answer a list 400 (a deep page), so the spec lists it.
    #[test]
    fn list_lists_a_400_for_a_deep_page() {
        let bare = ViewSet::for_model(schema(), &["id", "title"]);
        let paths = bare.openapi_paths("/api/posts", "Post");
        assert!(op_json(&paths[0].1.get)["responses"]["400"].is_object());
        let paths = bare.max_offset(0).openapi_paths("/api/posts", "Post");
        assert!(op_json(&paths[0].1.get)["responses"]["400"].is_null());
        let paths = ViewSet::for_model(schema(), &["id", "title"])
            .max_offset(0)
            .search_fields(&["title"])
            .openapi_paths("/api/posts", "Post");
        assert!(op_json(&paths[0].1.get)["responses"]["400"].is_object());
    }

    /// A caller who may write but not retrieve gets only the key back.
    #[test]
    fn writes_document_the_key_only_body() {
        let perms = ViewSetPerms {
            retrieve: vec!["post.view".into()],
            ..Default::default()
        };
        let paths = vs().permissions(perms).openapi_paths("/api/posts", "Post");
        for (name, v) in [
            ("create", op_json(&paths[0].1.post)),
            ("put", op_json(&paths[1].1.put)),
            ("patch", op_json(&paths[1].1.patch)),
        ] {
            let code = if name == "create" { "201" } else { "200" };
            let any = &v["responses"][code]["content"]["application/json"]["schema"]["anyOf"];
            assert_eq!(any[0]["$ref"], "#/components/schemas/Post", "{name}: {v}");
            assert_eq!(any[1]["required"][0], "id", "{name}: {v}");
        }
        let open = vs().openapi_paths("/api/posts", "Post");
        assert_eq!(
            op_json(&open[0].1.post)["responses"]["201"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Post"
        );
    }
}
