//! Sign up, log in, log out. Shoppers are users of the tenant without any
//! right; the framework's member session keeps them logged in.

use std::collections::HashMap;

use axum::extract::{Form, Query};
use axum::http::StatusCode;
use axum::response::Response;
use rustango::auth::decorators::safe_next;
use rustango::auth::login_throttle::{self, ClientIp, LoginScope};
use rustango::auth::passwords::{hash_async, strength_score};
use rustango::auth::User;
use rustango::core::tenant::TenantSlug;
use rustango::forms::{Form as _, FormErrors};
use rustango::http::messages::Level;
use rustango::templates::tera::Context;
use rustango::tenancy::member_session;
use rustango::tenancy::{auth::authenticate_user, auth::Authenticated};
use rustango::Form;

use super::cart;
use super::visit::{add_cookie, clean, said, Oops, Visit};

/// How long a login lasts, in seconds.
const LOGIN: i64 = 7 * 24 * 3600;

type Words = HashMap<String, String>;

/// Where to go after the login: a page of this shop, whatever was asked.
fn next(asked: &Words) -> String {
    let next = asked.get("next").and_then(|n| safe_next(n));
    // Not back to the form just sent.
    let next = next.filter(|n| !n.starts_with("/account/"));
    next.unwrap_or_else(|| "/".to_owned())
}

/// `GET /account/login`
pub async fn ask_login(visit: Visit, Query(asked): Query<Words>) -> Result<Response, Oops> {
    form(&visit, "login.html", StatusCode::OK, &asked, None).await
}

/// `GET /account/signup`
pub async fn ask_sign_up(visit: Visit, Query(asked): Query<Words>) -> Result<Response, Oops> {
    form(&visit, "signup.html", StatusCode::OK, &asked, None).await
}

async fn form(
    visit: &Visit,
    template: &str,
    status: StatusCode,
    posted: &Words,
    errors: Option<&FormErrors>,
) -> Result<Response, Oops> {
    let mut ctx = Context::new();
    ctx.insert("next", &next(posted));
    ctx.insert("username", &posted.get("username"));
    ctx.insert("email", &posted.get("email"));
    ctx.insert("errors", &errors.map(said).unwrap_or_default());
    visit.page_with(status, template, ctx).await
}

/// `POST /account/login`
pub async fn login(
    visit: Visit,
    ip: ClientIp,
    Form(posted): Form<Words>,
) -> Result<Response, Oops> {
    let word = |k: &str| posted.get(k).map(String::as_str).unwrap_or_default();
    let (name, password) = (word("username").trim().to_lowercase(), word("password"));
    let tenant = tenant(&visit)?;
    // The same limits and locks as the admin's login page.
    let scope = LoginScope::Tenant(tenant.clone());
    let attempt = match login_throttle::shared().begin(&scope, &ip, &name).await {
        Ok(attempt) => attempt,
        Err(refused) => return Ok(refused.into_response()),
    };
    // PostgreSQL has no text with a NUL in it.
    let known = match name.contains('\0') {
        true => None,
        false => authenticate_user(visit.pool(), &tenant, &name, password).await?,
    };
    let user = match known {
        Some(Authenticated::Done(user)) => user.complete(visit.pool()).await,
        // A user of the admin with a second factor.
        Some(_) => {
            attempt.prompted().await;
            return refuse(&visit, &posted, "This account cannot log in here.").await;
        }
        None => {
            attempt.failed().await;
            return refuse(&visit, &posted, "Wrong user name or password.").await;
        }
    };
    attempt.succeeded().await;
    enter(visit, user, &next(&posted), "Welcome back.").await
}

async fn refuse(visit: &Visit, posted: &Words, why: &str) -> Result<Response, Oops> {
    let mut errors = FormErrors::default();
    errors.add_non_field(why);
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    form(visit, "login.html", status, posted, Some(&errors)).await
}

#[derive(Form, Debug)]
#[form(validate = "check")]
pub struct NewShopper {
    #[form(min_length = 3, max_length = 30, clean = "name")]
    username: String,
    #[form(min_length = 3, max_length = 254, clean = "address")]
    email: String,
    #[form(max_length = 200)]
    password: String,
}

impl NewShopper {
    fn name(text: &str) -> Result<String, String> {
        let name = text.trim().to_lowercase();
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        match name.chars().all(plain) {
            true => Ok(name),
            false => Err("Use only letters, digits and . _ -".to_owned()),
        }
    }

    fn address(text: &str) -> Result<String, String> {
        let address = clean(text).to_lowercase();
        let parts = address.split_once('@');
        let good = parts.is_some_and(|(name, host)| {
            !name.is_empty() && host.contains('.') && !host.contains('@')
        });
        match good && !address.contains(char::is_whitespace) {
            true => Ok(address),
            false => Err("This is no email address.".to_owned()),
        }
    }

    fn check(&self) -> Result<(), FormErrors> {
        let mut errors = FormErrors::default();
        if !strength_score(&self.password).is_empty() || self.password.contains(&self.username) {
            errors.add(
                "password",
                "Use at least 12 characters, not only small letters, and not your name.",
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// `POST /account/signup`
pub async fn sign_up(visit: Visit, Form(posted): Form<Words>) -> Result<Response, Oops> {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let new = match NewShopper::parse(&posted) {
        Ok(new) => new,
        Err(errors) => return form(&visit, "signup.html", status, &posted, Some(&errors)).await,
    };
    let hash = hash_async(&new.password).await?;
    let mut user = User::new(new.username, hash);
    user.email = Some(new.email);
    match user.save(visit.pool()).await {
        Ok(_) => {}
        Err(e) if e.is_unique_violation() => {
            let mut errors = FormErrors::default();
            errors.add_non_field("There is an account with this name or address already.");
            return form(&visit, "signup.html", status, &posted, Some(&errors)).await;
        }
        Err(e) => return Err(e.into()),
    }
    enter(visit, user, &next(&posted), "Your account is ready.").await
}

async fn enter(mut visit: Visit, user: User, next: &str, welcome: &str) -> Result<Response, Oops> {
    let tenant = tenant(&visit)?;
    let secret = visit.shop().session_secret();
    let cookie = member_session::mint_cookie(secret, &user, &tenant, LOGIN)?;
    cart::take_along(&mut visit, user).await?;
    visit.session.cycle_id();
    let mut response = visit.say(Level::Success, welcome, next);
    add_cookie(&mut response, &cookie);
    Ok(response)
}

/// `POST /account/logout`: on every device.
pub async fn logout(visit: Visit) -> Result<Response, Oops> {
    let mut response = visit.say(Level::Info, "You are logged out.", "/");
    if let Some(user) = &visit.user {
        let cookie = member_session::logout(visit.pool(), user).await?;
        add_cookie(&mut response, &cookie);
    }
    Ok(response)
}

fn tenant(visit: &Visit) -> Result<TenantSlug, Oops> {
    TenantSlug::of(&visit.shop().org).ok_or_else(|| Oops::missing("There is no such shop."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_stays_in_the_shop() {
        for bad in [
            "https://evil.example",
            "//evil.example",
            "/\\evil.example",
            "",
        ] {
            let asked = Words::from([("next".to_owned(), bad.to_owned())]);
            assert_eq!(next(&asked), "/", "{bad}");
        }
        let asked = Words::from([("next".to_owned(), "/orders/3".to_owned())]);
        assert_eq!(next(&asked), "/orders/3");
    }

    #[test]
    fn a_sign_up_needs_plain_names_and_a_strong_password() {
        let ask = |name: &str, email: &str, password: &str| {
            let of = |k: &str, v: &str| (k.to_owned(), v.to_owned());
            NewShopper::parse(&Words::from([
                of("username", name),
                of("email", email),
                of("password", password),
            ]))
        };
        let good = ask(" Anna ", "Anna@Example.com", "blue-Horse-42x").unwrap();
        assert_eq!(
            (&*good.username, &*good.email),
            ("anna", "anna@example.com")
        );
        assert!(ask("<b>", "a@b.co", "blue-Horse-42x").is_err());
        assert!(ask("anna", "a@b", "blue-Horse-42x").is_err());
        assert!(ask("anna", "a@b.co", "password").is_err());
        assert!(ask("anna", "a@b.co", "my-anna-secret-1").is_err());
    }
}
