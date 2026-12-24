//! What every page needs: the shop, the visitor and the page around the answer.

use std::sync::Arc;

use axum::extract::{Extension, FromRequestParts, OriginalUri};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Redirect, Response};
use rustango::auth::decorators::redirect_to_login;
use rustango::auth::session_store::CurrentSession;
use rustango::auth::signed_cookie::sign_tagged;
use rustango::auth::User;
use rustango::http::error_pages::{KeepBody, PageError};
use rustango::http::messages::{self, Level};
use rustango::sql::Pool;
use rustango::templates::tera::{Context, Tera};
use rustango::tenancy::extractors::TenantScope;
use rustango::tenancy::member_auth::CurrentMember;

use super::cart;
use crate::tables::ShelfError;

/// A page that could not be made.
pub struct Oops(PageError);

impl Oops {
    pub fn missing(what: &str) -> Self {
        Self(PageError::not_found(what))
    }
}

impl IntoResponse for Oops {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

macro_rules! server_error {
    ($($e:ty),*) => { $(impl From<$e> for Oops {
        fn from(e: $e) -> Self { Self(PageError::server(e)) }
    })* };
}
server_error!(
    rustango::sql::ExecError,
    rustango::sql::UnsavedRow,
    rustango::tenancy::TenancyError,
    rustango::auth::passwords::PasswordError,
    rustango::templates::tera::Error,
    rustango::jobs::JobError,
    rustango_dynmodels::DynModelError
);

impl From<ShelfError> for Oops {
    fn from(e: ShelfError) -> Self {
        match e {
            ShelfError::Closed(why) => {
                tracing::warn!(%why, "the shop is closed");
                Self(PageError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The shop is being changed. Please come back in a few minutes.",
                ))
            }
            ShelfError::Table(e) => e.into(),
        }
    }
}

/// One request of one visitor in one shop.
pub struct Visit {
    shop: TenantScope,
    pub user: Option<User>,
    pub session: CurrentSession,
    headers: HeaderMap,
    uri: Uri,
    tera: Arc<Tera>,
}

impl<S: Send + Sync> FromRequestParts<S> for Visit {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        let shop = TenantScope::from_request_parts(parts, state).await;
        let shop = shop.map_err(IntoResponse::into_response)?;
        let CurrentMember(user) = CurrentMember::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let session = CurrentSession::from_request_parts(parts, state).await;
        let tera = Extension::<Arc<Tera>>::from_request_parts(parts, state).await;
        let uri = OriginalUri::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Self {
            shop,
            user,
            session: session.map_err(IntoResponse::into_response)?,
            headers: parts.headers.clone(),
            uri: uri.0,
            tera: tera.map_err(IntoResponse::into_response)?.0,
        })
    }
}

impl Visit {
    pub fn pool(&self) -> &Pool {
        self.shop.pool()
    }

    pub fn shop(&self) -> &TenantScope {
        &self.shop
    }

    /// The signed-in user's key.
    pub fn user_id(&self) -> Option<i64> {
        self.user.as_ref().and_then(|u| u.id.get().copied())
    }

    /// The page `template` with the frame's own values around `ctx`.
    pub async fn page(&self, template: &str, ctx: Context) -> Result<Response, Oops> {
        self.page_with(StatusCode::OK, template, ctx).await
    }

    pub async fn page_with(
        &self,
        status: StatusCode,
        template: &str,
        mut ctx: Context,
    ) -> Result<Response, Oops> {
        ctx.insert("shop_name", &self.shop.org.display_name);
        ctx.insert("user_name", &self.user.as_ref().map(|u| &u.username));
        ctx.insert("pieces_in_cart", &cart::pieces(self).await?);
        let here = self.uri.path_and_query().map_or("/", |p| p.as_str());
        ctx.insert("here", here);
        ctx.insert("query", self.uri.query().unwrap_or_default());
        let cookies = [
            rustango::forms::csrf::stamp_into_context(&self.headers, &mut ctx),
            messages::stamp_into_context(&self.secret(), &self.headers, &mut ctx),
        ];
        let html = self.tera.render(template, &ctx)?;
        // A form shown again with its errors is no error page.
        let mut page = (status, KeepBody, Html(html)).into_response();
        for cookie in cookies.into_iter().flatten() {
            add_cookie(&mut page, &cookie);
        }
        // Pages show the cart and the name of this visitor.
        let private = HeaderValue::from_static("no-store");
        page.headers_mut().insert(header::CACHE_CONTROL, private);
        Ok(page)
    }

    /// To `url`, where `text` is shown once.
    pub fn say(&self, level: Level, text: &str, url: &str) -> Response {
        messages::redirect_with_message(&self.secret(), &self.headers, level, text, url)
    }

    pub fn go(url: &str) -> Response {
        Redirect::to(url).into_response()
    }

    /// To the login page, and back to `next` after it.
    pub fn sign_in_first(next: &str) -> Response {
        redirect_to_login("/account/login", "next", next)
    }

    fn secret(&self) -> [u8; 32] {
        sign_tagged(self.shop.session_secret(), b"shop-messages", b"")
    }
}

pub fn add_cookie(response: &mut Response, cookie: &str) {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

/// The posted text without what no text column takes.
pub fn clean(text: &str) -> String {
    let keep = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
    text.trim().chars().filter(keep).collect()
}

/// The first message of each field, for the page of the form.
pub fn said(errors: &rustango::forms::FormErrors) -> std::collections::BTreeMap<String, String> {
    let mut all: std::collections::BTreeMap<_, _> = errors
        .fields()
        .iter()
        .filter_map(|(name, said)| Some((name.clone(), said.first()?.clone())))
        .collect();
    if let Some(first) = errors.non_field().first() {
        all.insert("form".to_owned(), first.clone());
    }
    all
}
