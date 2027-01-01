//! Build an OpenAPI spec, and optionally serve Swagger UI.
//!
//! The output is 3.1.0. A spec with a `QUERY` operation, added
//! through [`PathItem::query`], becomes 3.2.0, the version that added
//! the `query` Path Item field.
//!
//! There are three ways to fill a spec, and you can mix them:
//!
//! 1. By hand, with [`OpenApiSpec::new`] and the `add_*` methods.
//! 2. From a serializer, with [`Schema::for_serializer`] behind the
//!    `serializer` feature. It reads the field metadata from any
//!    `#[derive(Serializer)]` type.
//! 3. From a ViewSet, with its `openapi_paths` method, which returns
//!    the paths and operations it routes.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::api::openapi::{OpenApiSpec, PathItem, Operation, Response, Schema};
//!
//! let spec = OpenApiSpec::new("My API", "1.0.0")
//!     .description("Customer-facing public API")
//!     .server("https://api.example.com", "Production")
//!     .add_schema("Post", Schema::object()
//!         .property("id", Schema::integer())
//!         .property("title", Schema::string())
//!         .required(["id", "title"]))
//!     .add_path("/posts", PathItem::new()
//!         .get(Operation::new()
//!             .summary("List posts")
//!             .response("200", Response::new("OK")
//!                 .json_content(Schema::array_of(Schema::ref_("Post"))))));
//!
//! // Mount /openapi.json and /docs, with Swagger UI from a CDN:
//! let app = axum::Router::new().merge(rustango::api::openapi::router::openapi_router(spec));
//! ```
//!
//! [`OpenApiSpec::new`]: crate::api::openapi::OpenApiSpec::new
//! [`PathItem::query`]: crate::api::openapi::PathItem::query
//! [`Schema::for_serializer`]: crate::api::openapi::Schema::for_serializer

pub mod router;

mod schema_for;
pub use schema_for::OpenApiSchema;
#[doc(hidden)]
pub use schema_for::{FromSchema, FromTextEnum, SchemaOf};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

// =====================================================================
// Top-level spec
// =====================================================================

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct OpenApiSpec {
    pub openapi: String,
    pub info: Info,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<Server>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub paths: IndexMap<String, PathItem>,
    #[serde(skip_serializing_if = "Components::is_empty")]
    pub components: Components,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<Tag>,
    #[serde(skip_serializing_if = "Vec::is_empty", rename = "security")]
    pub security_requirements: Vec<IndexMap<String, Vec<String>>>,
}

impl OpenApiSpec {
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            openapi: "3.1.0".into(),
            info: Info::new(title, version),
            servers: Vec::new(),
            paths: IndexMap::new(),
            components: Components::default(),
            tags: Vec::new(),
            security_requirements: Vec::new(),
        }
    }

    /// The API's description, shown under the title (CommonMark).
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.info.description = Some(d.into());
        self
    }

    #[must_use]
    pub fn contact(mut self, name: impl Into<String>, email: Option<String>) -> Self {
        self.info.contact = Some(Contact {
            name: Some(name.into()),
            email,
            url: None,
        });
        self
    }

    #[must_use]
    pub fn license(mut self, name: impl Into<String>, url: Option<String>) -> Self {
        self.info.license = Some(License {
            name: name.into(),
            url,
        });
        self
    }

    #[must_use]
    pub fn server(mut self, url: impl Into<String>, description: impl Into<String>) -> Self {
        self.servers.push(Server {
            url: url.into(),
            description: Some(description.into()),
        });
        self
    }

    #[must_use]
    pub fn add_path(mut self, path: impl Into<String>, item: PathItem) -> Self {
        // The `query` Path Item field arrived in OpenAPI 3.2, so a
        // spec that uses one must say 3.2.0. Everything else stays
        // 3.1.0, which more tools understand.
        if item.query.is_some() {
            self.openapi = "3.2.0".into();
        }
        self.paths.insert(path.into(), item);
        self
    }

    #[must_use]
    pub fn add_schema(mut self, name: impl Into<String>, schema: Schema) -> Self {
        self.components.schemas.insert(name.into(), schema);
        self
    }

    #[must_use]
    pub fn add_security_scheme(mut self, name: impl Into<String>, scheme: SecurityScheme) -> Self {
        self.components.security_schemes.insert(name.into(), scheme);
        self
    }

    /// Require this security scheme on every operation, unless an
    /// operation sets its own.
    #[must_use]
    pub fn require_security(
        mut self,
        scheme_name: impl Into<String>,
        scopes: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut req = IndexMap::new();
        req.insert(scheme_name.into(), scopes.into_iter().collect());
        self.security_requirements.push(req);
        self
    }

    #[must_use]
    pub fn add_tag(mut self, name: impl Into<String>, description: Option<String>) -> Self {
        self.tags.push(Tag {
            name: name.into(),
            description,
        });
        self
    }

    /// Render the spec as indented JSON.
    ///
    /// # Panics
    /// Only if one of the spec types fails to serialize, which the
    /// tests rule out.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("OpenApiSpec serialize")
    }
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Info {
    pub title: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<Contact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<License>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct Contact {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct License {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Server {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Tag {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Info {
    /// `title` and `version`; every optional field empty.
    #[must_use]
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            version: version.into(),
            description: None,
            contact: None,
            license: None,
        }
    }
}

impl License {
    /// A license called `name`, with no URL.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            url: None,
        }
    }
}

impl Server {
    /// A server at `url`, with no description.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            description: None,
        }
    }
}

impl Tag {
    /// A tag called `name`, with no description.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
        }
    }
}

// =====================================================================
// Components
// =====================================================================

#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct Components {
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub schemas: IndexMap<String, Schema>,
    #[serde(skip_serializing_if = "IndexMap::is_empty", rename = "securitySchemes")]
    pub security_schemes: IndexMap<String, SecurityScheme>,
}

impl Components {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty() && self.security_schemes.is_empty()
    }
}

// =====================================================================
// Path + Operation
// =====================================================================

#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct PathItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub get: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Operation>,
    /// The `QUERY` operation from RFC 10008. It is a Path Item field
    /// in OpenAPI 3.2, so a spec with one is emitted as 3.2.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<Operation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<Parameter>,
}

impl PathItem {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every operation the path has.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    pub(crate) fn operations_mut(&mut self) -> impl Iterator<Item = &mut Operation> {
        [
            &mut self.get,
            &mut self.post,
            &mut self.put,
            &mut self.patch,
            &mut self.delete,
            &mut self.head,
            &mut self.options,
            &mut self.query,
        ]
        .into_iter()
        .flatten()
    }

    #[must_use]
    pub fn summary(mut self, s: impl Into<String>) -> Self {
        self.summary = Some(s.into());
        self
    }

    #[must_use]
    pub fn get(mut self, op: Operation) -> Self {
        self.get = Some(op);
        self
    }
    #[must_use]
    pub fn post(mut self, op: Operation) -> Self {
        self.post = Some(op);
        self
    }
    #[must_use]
    pub fn put(mut self, op: Operation) -> Self {
        self.put = Some(op);
        self
    }
    #[must_use]
    pub fn patch(mut self, op: Operation) -> Self {
        self.patch = Some(op);
        self
    }
    #[must_use]
    pub fn delete(mut self, op: Operation) -> Self {
        self.delete = Some(op);
        self
    }
    /// Attach the `QUERY` operation. Any spec holding this path is
    /// then emitted as OpenAPI 3.2.0.
    #[must_use]
    pub fn query(mut self, op: Operation) -> Self {
        self.query = Some(op);
        self
    }
    #[must_use]
    pub fn parameter(mut self, p: Parameter) -> Self {
        self.parameters.push(p);
        self
    }

    /// A description for every operation on this path.
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }
    /// The `HEAD` operation for this path.
    #[must_use]
    pub fn head(mut self, op: Operation) -> Self {
        self.head = Some(op);
        self
    }
    /// The `OPTIONS` operation for this path.
    #[must_use]
    pub fn options(mut self, op: Operation) -> Self {
        self.options = Some(op);
        self
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct Operation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "operationId")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<Parameter>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "requestBody")]
    pub request_body: Option<RequestBody>,
    pub responses: IndexMap<String, Response>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<Vec<IndexMap<String, Vec<String>>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<bool>,
}

impl Operation {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn summary(mut self, s: impl Into<String>) -> Self {
        self.summary = Some(s.into());
        self
    }

    /// A longer explanation of what the operation does (CommonMark).
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }

    #[must_use]
    pub fn operation_id(mut self, id: impl Into<String>) -> Self {
        self.operation_id = Some(id.into());
        self
    }

    #[must_use]
    pub fn tag(mut self, t: impl Into<String>) -> Self {
        self.tags.push(t.into());
        self
    }

    #[must_use]
    pub fn parameter(mut self, p: Parameter) -> Self {
        self.parameters.push(p);
        self
    }

    #[must_use]
    pub fn request_body(mut self, body: RequestBody) -> Self {
        self.request_body = Some(body);
        self
    }

    #[must_use]
    pub fn response(mut self, status: impl Into<String>, response: Response) -> Self {
        self.responses.insert(status.into(), response);
        self
    }

    /// Drop the global security for this operation, marking it as
    /// needing no auth.
    #[must_use]
    pub fn no_security(mut self) -> Self {
        self.security = Some(Vec::new());
        self
    }

    #[must_use]
    pub fn require_security(
        mut self,
        scheme_name: impl Into<String>,
        scopes: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut req = IndexMap::new();
        req.insert(scheme_name.into(), scopes.into_iter().collect());
        self.security.get_or_insert_with(Vec::new).push(req);
        self
    }

    #[must_use]
    pub fn deprecated(mut self) -> Self {
        self.deprecated = Some(true);
        self
    }
}

// =====================================================================
// Parameters / Request body / Response
// =====================================================================

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ParameterIn {
    Query,
    Header,
    Path,
    Cookie,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Parameter {
    pub name: String,
    #[serde(rename = "in")]
    pub location: ParameterIn,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    pub schema: Schema,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
}

impl Parameter {
    pub fn path(name: impl Into<String>, schema: Schema) -> Self {
        Self {
            name: name.into(),
            location: ParameterIn::Path,
            description: None,
            required: true,
            schema,
            example: None,
        }
    }
    pub fn query(name: impl Into<String>, schema: Schema) -> Self {
        Self {
            name: name.into(),
            location: ParameterIn::Query,
            description: None,
            required: false,
            schema,
            example: None,
        }
    }
    pub fn header(name: impl Into<String>, schema: Schema) -> Self {
        Self {
            name: name.into(),
            location: ParameterIn::Header,
            description: None,
            required: false,
            schema,
            example: None,
        }
    }
    /// A cookie parameter; set `required` and `description` as for a query one.
    #[must_use]
    pub fn cookie(name: impl Into<String>, schema: Schema) -> Self {
        Self {
            location: ParameterIn::Cookie,
            ..Self::query(name, schema)
        }
    }

    #[must_use]
    pub fn required(mut self, r: bool) -> Self {
        self.required = r;
        self
    }
    /// What the parameter is for.
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }
    /// An example value, serialized to JSON; a value that does not serialize is left out.
    #[must_use]
    pub fn example(mut self, v: impl Serialize) -> Self {
        self.example = serde_json::to_value(v).ok();
        self
    }
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct RequestBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub content: IndexMap<String, MediaType>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
}

impl RequestBody {
    #[must_use]
    pub fn json(schema: Schema) -> Self {
        let mut content = IndexMap::new();
        content.insert(
            "application/json".to_owned(),
            MediaType {
                schema,
                example: None,
            },
        );
        Self {
            description: None,
            content,
            required: true,
        }
    }

    #[must_use]
    pub fn form(schema: Schema) -> Self {
        let mut content = IndexMap::new();
        content.insert(
            "application/x-www-form-urlencoded".to_owned(),
            MediaType {
                schema,
                example: None,
            },
        );
        Self {
            description: None,
            content,
            required: true,
        }
    }

    /// Accept another content type on this body.
    ///
    /// A handler that takes both JSON and form-encoded input has to
    /// say so, or a generated client picks one and the other 415s.
    #[must_use]
    pub fn and_content(mut self, content_type: impl Into<String>, schema: Schema) -> Self {
        self.content.insert(
            content_type.into(),
            MediaType {
                schema,
                example: None,
            },
        );
        self
    }

    /// What the request body is for.
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }
    #[must_use]
    pub fn required(mut self, r: bool) -> Self {
        self.required = r;
        self
    }
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Response {
    pub description: String,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub content: IndexMap<String, MediaType>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub headers: IndexMap<String, Header>,
}

impl Response {
    pub fn new(description: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            content: IndexMap::new(),
            headers: IndexMap::new(),
        }
    }

    #[must_use]
    pub fn json_content(mut self, schema: Schema) -> Self {
        self.content
            .insert("application/json".to_owned(), MediaType::new(schema));
        self
    }

    /// Add a body of `content_type`.
    #[must_use]
    pub fn content(mut self, content_type: impl Into<String>, media: MediaType) -> Self {
        self.content.insert(content_type.into(), media);
        self
    }

    #[must_use]
    pub fn header(mut self, name: impl Into<String>, schema: Schema) -> Self {
        self.headers.insert(name.into(), Header::new(schema));
        self
    }
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct MediaType {
    pub schema: Schema,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Header {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub schema: Schema,
}

impl MediaType {
    /// Content of shape `schema`, with no example.
    #[must_use]
    pub fn new(schema: Schema) -> Self {
        Self {
            schema,
            example: None,
        }
    }

    /// An example body, serialized to JSON; a value that does not serialize is left out.
    #[must_use]
    pub fn example(mut self, v: impl Serialize) -> Self {
        self.example = serde_json::to_value(v).ok();
        self
    }
}

impl Header {
    /// A header of shape `schema`, with no description.
    #[must_use]
    pub fn new(schema: Schema) -> Self {
        Self {
            description: None,
            schema,
        }
    }

    /// What the header means.
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }
}

// =====================================================================
// Schema: the part of JSON Schema that OpenAPI 3.1 uses
// =====================================================================

/// A JSON Schema fragment, as OpenAPI 3.1 uses it.
///
/// Start from a builder such as [`Schema::object`] or
/// [`Schema::string`], then chain `.required(...)`, `.format(...)`
/// and the rest.
#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct Schema {
    #[serde(skip_serializing_if = "Option::is_none", rename = "$ref")]
    pub ref_: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    pub type_: Option<SchemaType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub properties: IndexMap<String, Schema>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<Schema>>,
    /// Set by [`Schema::nullable`] on a `$ref`, which takes no sibling `type`.
    #[serde(skip_serializing_if = "Vec::is_empty", rename = "anyOf")]
    pub any_of: Vec<Schema>,
    #[serde(skip_serializing_if = "Vec::is_empty", rename = "enum")]
    pub enum_: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "minLength")]
    pub min_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "maxLength")]
    pub max_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "additionalProperties"
    )]
    pub additional_properties: Option<Box<Schema>>,
}

/// A JSON Schema `type`: one name, or several (`["string", "null"]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaType(Vec<String>);

impl SchemaType {
    /// The type names, in order.
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.0
    }
}

impl From<&str> for SchemaType {
    fn from(t: &str) -> Self {
        Self(vec![t.to_owned()])
    }
}

impl From<String> for SchemaType {
    fn from(t: String) -> Self {
        Self(vec![t])
    }
}

impl Serialize for SchemaType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => s.serialize_str(one),
            many => many.serialize(s),
        }
    }
}

impl Schema {
    /// Point at a schema already in `components.schemas`.
    #[must_use]
    pub fn ref_(name: impl AsRef<str>) -> Self {
        Self {
            ref_: Some(format!("#/components/schemas/{}", name.as_ref())),
            ..Default::default()
        }
    }

    fn typed(t: &'static str) -> Self {
        Self {
            type_: Some(t.into()),
            ..Default::default()
        }
    }

    #[must_use]
    pub fn string() -> Self {
        Self::typed("string")
    }
    #[must_use]
    pub fn integer() -> Self {
        let mut s = Self::typed("integer");
        s.format = Some("int64".into());
        s
    }
    #[must_use]
    pub fn int32() -> Self {
        let mut s = Self::typed("integer");
        s.format = Some("int32".into());
        s
    }
    #[must_use]
    pub fn number() -> Self {
        Self::typed("number")
    }
    #[must_use]
    pub fn boolean() -> Self {
        Self::typed("boolean")
    }
    #[must_use]
    pub fn object() -> Self {
        Self::typed("object")
    }
    #[must_use]
    pub fn array_of(items: Schema) -> Self {
        Self {
            type_: Some("array".into()),
            items: Some(Box::new(items)),
            ..Default::default()
        }
    }
    /// Any JSON object, with no constraints.
    #[must_use]
    pub fn any_object() -> Self {
        Self {
            type_: Some("object".into()),
            additional_properties: Some(Box::new(Self::default())),
            ..Default::default()
        }
    }
    #[must_use]
    pub fn datetime() -> Self {
        let mut s = Self::string();
        s.format = Some("date-time".into());
        s
    }
    #[must_use]
    pub fn date() -> Self {
        let mut s = Self::string();
        s.format = Some("date".into());
        s
    }
    #[must_use]
    pub fn uuid() -> Self {
        let mut s = Self::string();
        s.format = Some("uuid".into());
        s
    }
    /// Time of day. OpenAPI has no standard `time` format, so this is
    /// a `string` with format `time`, which most clients accept.
    #[must_use]
    pub fn time() -> Self {
        let mut s = Self::string();
        s.format = Some("time".into());
        s
    }
    /// Fixed-point decimal, sent as a `string` so no precision is
    /// lost to a JSON `number`. The `decimal` format is not
    /// registered, but it is widely understood.
    #[must_use]
    pub fn decimal() -> Self {
        let mut s = Self::string();
        s.format = Some("decimal".into());
        s
    }
    /// Raw bytes: a `string` with `format: byte`, so base64.
    #[must_use]
    pub fn binary() -> Self {
        let mut s = Self::string();
        s.format = Some("byte".into());
        s
    }
    #[must_use]
    pub fn email() -> Self {
        let mut s = Self::string();
        s.format = Some("email".into());
        s
    }
    #[must_use]
    pub fn uri() -> Self {
        let mut s = Self::string();
        s.format = Some("uri".into());
        s
    }

    #[must_use]
    pub fn property(mut self, name: impl Into<String>, schema: Schema) -> Self {
        self.properties.insert(name.into(), schema);
        self
    }

    #[must_use]
    pub fn required<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required.extend(fields.into_iter().map(Into::into));
        self
    }

    /// Also accept JSON `null`. OpenAPI 3.1 has no `nullable` keyword:
    /// this adds `"null"` to `type` (and `enum`), or wraps a `$ref` in `anyOf`.
    #[must_use]
    pub fn nullable(mut self) -> Self {
        // An `enum` limits values whether or not `type` is set.
        if !self.enum_.is_empty() && !self.enum_.contains(&Value::Null) {
            self.enum_.push(Value::Null);
        }
        if let Some(t) = &mut self.type_ {
            if !t.0.iter().any(|n| n == "null") {
                t.0.push("null".into());
            }
            return self;
        }
        if self.ref_.is_some() {
            let null = Self {
                type_: Some("null".into()),
                ..Self::default()
            };
            let description = self.description.take();
            return Self {
                any_of: vec![self, null],
                description,
                ..Self::default()
            };
        }
        // No `type` and no `$ref`: free-form already admits null.
        self
    }

    /// Add the limits a write enforces: `field`'s choices and bounds,
    /// each overridden by a given value. Used by the ViewSet and the
    /// `Serializer` derive.
    #[doc(hidden)]
    #[must_use]
    pub fn field_limits(
        mut self,
        field: Option<&crate::core::FieldSchema>,
        max_length: Option<u64>,
        min_length: Option<u64>,
        min: Option<i64>,
        max: Option<i64>,
    ) -> Self {
        if let Some(choices) = field.and_then(|f| f.choices) {
            self.enum_ = choices.iter().map(|(v, _)| Value::from(*v)).collect();
            // A write takes "" for a blank field, whatever its choices.
            let empty = Value::from("");
            if field.is_some_and(|f| f.blank) && !self.enum_.contains(&empty) {
                self.enum_.push(empty);
            }
            if self
                .type_
                .as_ref()
                .is_some_and(|t| t.0.iter().any(|n| n == "null"))
            {
                self.enum_.push(Value::Null);
            }
        }
        if let Some(n) = max_length.or_else(|| field.and_then(|f| f.max_length).map(u64::from)) {
            self.max_length = Some(n);
        }
        if let Some(n) = min_length {
            self.min_length = Some(n);
        }
        if let Some(n) = min.or_else(|| field.and_then(|f| f.min)) {
            self.minimum = Some(n as f64);
        }
        if let Some(n) = max.or_else(|| field.and_then(|f| f.max)) {
            self.maximum = Some(n as f64);
        }
        self
    }

    #[must_use]
    pub fn enum_<I, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = V>,
        V: Serialize,
    {
        self.enum_ = values
            .into_iter()
            .filter_map(|v| serde_json::to_value(v).ok())
            .collect();
        self
    }

    /// What the schema describes.
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }

    #[must_use]
    pub fn format(mut self, f: impl Into<String>) -> Self {
        self.format = Some(f.into());
        self
    }

    /// An example value, serialized to JSON; a value that does not serialize is left out.
    #[must_use]
    pub fn example(mut self, v: impl Serialize) -> Self {
        self.example = serde_json::to_value(v).ok();
        self
    }

    /// Set the schema's `default` value. It is not called `default`,
    /// to avoid clashing with `Default::default`.
    #[must_use]
    pub fn default_value(mut self, v: impl Serialize) -> Self {
        self.default = serde_json::to_value(v).ok();
        self
    }

    #[must_use]
    pub fn min_length(mut self, n: u64) -> Self {
        self.min_length = Some(n);
        self
    }
    #[must_use]
    pub fn max_length(mut self, n: u64) -> Self {
        self.max_length = Some(n);
        self
    }
    #[must_use]
    pub fn minimum(mut self, n: f64) -> Self {
        self.minimum = Some(n);
        self
    }
    #[must_use]
    pub fn maximum(mut self, n: f64) -> Self {
        self.maximum = Some(n);
        self
    }
    /// `anyOf`: matches when any of `schemas` does.
    #[must_use]
    pub fn any_of(mut self, schemas: Vec<Schema>) -> Self {
        self.any_of = schemas;
        self
    }
    /// `additionalProperties`: the shape of keys not listed in `properties`.
    #[must_use]
    pub fn additional_properties(mut self, schema: Schema) -> Self {
        self.additional_properties = Some(Box::new(schema));
        self
    }
}

// =====================================================================
// Security
// =====================================================================

/// How clients authenticate.
///
/// Build one with [`SecurityScheme::bearer`],
/// [`SecurityScheme::api_key_header`], [`SecurityScheme::basic`] or
/// [`SecurityScheme::oauth2_authorization_code`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
#[non_exhaustive]
pub enum SecurityScheme {
    #[serde(rename = "http")]
    Http {
        scheme: String,
        #[serde(skip_serializing_if = "Option::is_none", rename = "bearerFormat")]
        bearer_format: Option<String>,
    },
    #[serde(rename = "apiKey")]
    ApiKey {
        name: String,
        #[serde(rename = "in")]
        location: ParameterIn,
    },
    #[serde(rename = "oauth2")]
    OAuth2 { flows: OAuth2Flows },
    #[serde(rename = "openIdConnect")]
    OpenIdConnect {
        #[serde(rename = "openIdConnectUrl")]
        open_id_connect_url: String,
    },
}

impl SecurityScheme {
    #[must_use]
    pub fn bearer(format: impl Into<String>) -> Self {
        Self::Http {
            scheme: "bearer".into(),
            bearer_format: Some(format.into()),
        }
    }

    #[must_use]
    pub fn basic() -> Self {
        Self::Http {
            scheme: "basic".into(),
            bearer_format: None,
        }
    }

    #[must_use]
    pub fn api_key_header(name: impl Into<String>) -> Self {
        Self::ApiKey {
            name: name.into(),
            location: ParameterIn::Header,
        }
    }

    #[must_use]
    pub fn api_key_query(name: impl Into<String>) -> Self {
        Self::ApiKey {
            name: name.into(),
            location: ParameterIn::Query,
        }
    }

    #[must_use]
    pub fn oauth2_authorization_code(
        authorization_url: impl Into<String>,
        token_url: impl Into<String>,
        scopes: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        Self::OAuth2 {
            flows: OAuth2Flows {
                authorization_code: Some(OAuth2Flow {
                    authorization_url: Some(authorization_url.into()),
                    token_url: Some(token_url.into()),
                    refresh_url: None,
                    scopes: scopes.into_iter().collect(),
                }),
                ..Default::default()
            },
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct OAuth2Flows {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implicit: Option<OAuth2Flow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<OAuth2Flow>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "clientCredentials")]
    pub client_credentials: Option<OAuth2Flow>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "authorizationCode")]
    pub authorization_code: Option<OAuth2Flow>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct OAuth2Flow {
    #[serde(skip_serializing_if = "Option::is_none", rename = "authorizationUrl")]
    pub authorization_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "tokenUrl")]
    pub token_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "refreshUrl")]
    pub refresh_url: Option<String>,
    pub scopes: IndexMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn minimal_spec_serializes() {
        let spec = OpenApiSpec::new("Test API", "1.0.0");
        let json = spec.to_json();
        assert!(json.contains("\"openapi\": \"3.1.0\""));
        assert!(json.contains("\"title\": \"Test API\""));
        assert!(json.contains("\"version\": \"1.0.0\""));
        assert!(!json.contains("paths")); // empty paths skipped
    }

    #[test]
    fn schema_object_with_required_fields() {
        let s = Schema::object()
            .property("id", Schema::integer())
            .property("title", Schema::string())
            .property("draft", Schema::boolean())
            .required(["id", "title"]);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "object");
        assert_eq!(v["properties"]["id"]["type"], "integer");
        assert_eq!(v["properties"]["id"]["format"], "int64");
        assert_eq!(v["properties"]["title"]["type"], "string");
        assert_eq!(v["required"], json!(["id", "title"]));
    }

    #[test]
    fn schema_ref_uses_components_path() {
        let s = Schema::ref_("Post");
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["$ref"], "#/components/schemas/Post");
        // A `$ref` must carry no other fields.
        assert!(v.get("type").is_none());
    }

    #[test]
    fn schema_array_of_includes_items() {
        let s = Schema::array_of(Schema::ref_("Post"));
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "array");
        assert_eq!(v["items"]["$ref"], "#/components/schemas/Post");
    }

    #[test]
    fn schema_format_helpers() {
        assert_eq!(
            serde_json::to_value(Schema::datetime()).unwrap()["format"],
            "date-time"
        );
        assert_eq!(
            serde_json::to_value(Schema::uuid()).unwrap()["format"],
            "uuid"
        );
        assert_eq!(
            serde_json::to_value(Schema::email()).unwrap()["format"],
            "email"
        );
    }

    #[test]
    fn schema_enum_serializes_under_enum_key() {
        let s = Schema::string().enum_(["draft", "published", "archived"]);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["enum"], json!(["draft", "published", "archived"]));
    }

    #[test]
    fn nullable_field() {
        // 3.1 has no `nullable` keyword.
        let v = serde_json::to_value(Schema::string().nullable().nullable()).unwrap();
        assert_eq!(v["type"], json!(["string", "null"]));
        assert!(v.get("nullable").is_none());
    }

    #[test]
    fn nullable_enum_lists_null() {
        let v = serde_json::to_value(Schema::string().enum_(["a"]).nullable()).unwrap();
        assert_eq!(v["enum"], json!(["a", null]));
        let v = serde_json::to_value(Schema::default().enum_([1]).nullable()).unwrap();
        assert_eq!(v["enum"], json!([1, null]), "no `type`");
    }

    #[test]
    fn nullable_ref_wraps_in_any_of() {
        let v = serde_json::to_value(Schema::ref_("Post").nullable()).unwrap();
        assert_eq!(
            v,
            json!({"anyOf": [{"$ref": "#/components/schemas/Post"}, {"type": "null"}]})
        );
    }

    #[test]
    fn full_path_operation_serializes() {
        let spec = OpenApiSpec::new("API", "1.0")
            .add_schema(
                "Post",
                Schema::object()
                    .property("id", Schema::integer())
                    .property("title", Schema::string())
                    .required(["id", "title"]),
            )
            .add_path(
                "/posts",
                PathItem::new().get(
                    Operation::new()
                        .summary("List posts")
                        .operation_id("list_posts")
                        .tag("posts")
                        .response(
                            "200",
                            Response::new("OK")
                                .json_content(Schema::array_of(Schema::ref_("Post"))),
                        ),
                ),
            );
        let v: Value = serde_json::from_str(&spec.to_json()).unwrap();
        assert_eq!(v["paths"]["/posts"]["get"]["summary"], "List posts");
        assert_eq!(v["paths"]["/posts"]["get"]["operationId"], "list_posts");
        assert_eq!(v["paths"]["/posts"]["get"]["tags"][0], "posts");
        assert_eq!(
            v["paths"]["/posts"]["get"]["responses"]["200"]["content"]["application/json"]
                ["schema"]["items"]["$ref"],
            "#/components/schemas/Post"
        );
    }

    #[test]
    fn query_operation_serializes_and_bumps_version_to_3_2() {
        // A `query` operation lands in the `query` Path Item field
        // and pushes the spec version to 3.2.0.
        let spec = OpenApiSpec::new("API", "1.0")
            .add_schema("Post", Schema::object().property("title", Schema::string()))
            .add_path(
                "/posts",
                PathItem::new()
                    .get(
                        Operation::new()
                            .summary("List posts")
                            .response("200", Response::new("OK")),
                    )
                    .query(
                        Operation::new()
                            .summary("Search posts")
                            .operation_id("search_posts")
                            .request_body(RequestBody::json(Schema::ref_("Post")))
                            .response(
                                "200",
                                Response::new("OK")
                                    .json_content(Schema::array_of(Schema::ref_("Post"))),
                            ),
                    ),
            );
        let v: Value = serde_json::from_str(&spec.to_json()).unwrap();
        assert_eq!(v["openapi"], "3.2.0", "QUERY op must bump the version");
        assert_eq!(v["paths"]["/posts"]["query"]["summary"], "Search posts");
        assert_eq!(v["paths"]["/posts"]["query"]["operationId"], "search_posts");
        assert_eq!(
            v["paths"]["/posts"]["query"]["requestBody"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Post"
        );
        // GET on the same path is untouched.
        assert_eq!(v["paths"]["/posts"]["get"]["summary"], "List posts");
    }

    #[test]
    fn spec_without_query_stays_3_1() {
        let spec = OpenApiSpec::new("API", "1.0").add_path(
            "/posts",
            PathItem::new().get(Operation::new().response("200", Response::new("OK"))),
        );
        let v: Value = serde_json::from_str(&spec.to_json()).unwrap();
        assert_eq!(v["openapi"], "3.1.0");
        assert!(v["paths"]["/posts"].get("query").is_none());
    }

    #[test]
    fn path_parameter_is_required_by_default() {
        let p = Parameter::path("id", Schema::integer());
        assert!(p.required);
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["in"], "path");
        assert_eq!(v["required"], true);
        assert_eq!(v["name"], "id");
    }

    #[test]
    fn query_parameter_is_optional_by_default() {
        let p = Parameter::query("page", Schema::integer());
        assert!(!p.required);
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["in"], "query");
        assert!(v.get("required").is_none() || v["required"] == false);
    }

    #[test]
    fn request_body_json_helper() {
        let body = RequestBody::json(Schema::ref_("Post"));
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(
            v["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Post"
        );
        assert_eq!(v["required"], true);
    }

    #[test]
    fn security_bearer_jwt() {
        let s = SecurityScheme::bearer("JWT");
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "http");
        assert_eq!(v["scheme"], "bearer");
        assert_eq!(v["bearerFormat"], "JWT");
    }

    #[test]
    fn security_api_key_header() {
        let s = SecurityScheme::api_key_header("X-API-Key");
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "apiKey");
        assert_eq!(v["name"], "X-API-Key");
        assert_eq!(v["in"], "header");
    }

    #[test]
    fn security_oauth2_authorization_code() {
        let s = SecurityScheme::oauth2_authorization_code(
            "https://idp/auth",
            "https://idp/token",
            [("read".to_owned(), "Read access".to_owned())],
        );
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "oauth2");
        assert_eq!(
            v["flows"]["authorizationCode"]["authorizationUrl"],
            "https://idp/auth"
        );
        assert_eq!(
            v["flows"]["authorizationCode"]["tokenUrl"],
            "https://idp/token"
        );
        assert_eq!(
            v["flows"]["authorizationCode"]["scopes"]["read"],
            "Read access"
        );
    }

    #[test]
    fn global_security_propagates() {
        let spec = OpenApiSpec::new("API", "1.0")
            .add_security_scheme("bearerAuth", SecurityScheme::bearer("JWT"))
            .require_security("bearerAuth", []);
        let v: Value = serde_json::from_str(&spec.to_json()).unwrap();
        assert_eq!(v["security"][0]["bearerAuth"], json!([]));
        assert_eq!(
            v["components"]["securitySchemes"]["bearerAuth"]["type"],
            "http"
        );
    }

    #[test]
    fn operation_no_security_overrides_global() {
        let op = Operation::new()
            .summary("Public")
            .no_security()
            .response("200", Response::new("OK"));
        let v = serde_json::to_value(&op).unwrap();
        assert_eq!(v["security"], json!([]));
    }

    #[test]
    fn operation_require_security_with_scopes() {
        let op = Operation::new()
            .require_security("oauth2", ["read".to_owned(), "write".to_owned()])
            .response("200", Response::new("OK"));
        let v = serde_json::to_value(&op).unwrap();
        assert_eq!(v["security"][0]["oauth2"], json!(["read", "write"]));
    }

    #[test]
    fn server_and_contact_and_license() {
        let spec = OpenApiSpec::new("API", "1.0")
            .description("My great API")
            .server("https://api.example.com", "Production")
            .server("https://staging.example.com", "Staging")
            .contact("Devs", Some("devs@example.com".into()))
            .license("MIT", Some("https://opensource.org/license/mit".into()));
        let v: Value = serde_json::from_str(&spec.to_json()).unwrap();
        assert_eq!(v["info"]["description"], "My great API");
        assert_eq!(v["servers"][0]["url"], "https://api.example.com");
        assert_eq!(v["servers"][1]["description"], "Staging");
        assert_eq!(v["info"]["contact"]["email"], "devs@example.com");
        assert_eq!(v["info"]["license"]["name"], "MIT");
    }

    #[test]
    fn deprecated_operation_flagged() {
        let op = Operation::new()
            .deprecated()
            .response("200", Response::new("OK"));
        let v = serde_json::to_value(&op).unwrap();
        assert_eq!(v["deprecated"], true);
    }
}
