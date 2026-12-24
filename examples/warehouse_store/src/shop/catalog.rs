//! The list of products, one product, and its reviews.

use std::collections::HashMap;

use axum::extract::{Form, Path, Query};
use axum::http::StatusCode;
use axum::response::Response;
use rustango::api::pagination::Paginator;
use rustango::forms::Form as _;
use rustango::http::messages::Level;
use rustango::prelude::*;
use rustango::sql::ForeignKey;
use rustango::templates::tera::Context;
use rustango::Form;
use serde::Serialize;

use super::visit::{clean, said, Oops, Visit};
use crate::models::{OrderLine, Review};
use crate::tables::{categories, Product, Shelf};

const PER_PAGE: usize = 12;
const MAX_REVIEWS: i64 = 50;

/// The word in the address, what the list shows, the column, largest first.
const SORTS: [(&str, &str, &str, bool); 4] = [
    ("new", "Newest", "id", true),
    ("cheap", "Price: low to high", "price", false),
    ("dear", "Price: high to low", "price", true),
    ("name", "Name", "name", false),
];

type Words = HashMap<String, String>;

/// `GET /`. A word it does not know is left out, never an error.
pub async fn list(visit: Visit, Query(asked): Query<Words>) -> Result<Response, Oops> {
    let shelf = Shelf::open(visit.pool()).await?;
    let asked_for = |k: &str| asked.get(k).map(|v| clean(v)).unwrap_or_default();
    let q: String = asked_for("q").chars().take(100).collect();
    let category = asked_for("category").parse::<i64>().ok();
    let sort = asked_for("sort");
    let sort = SORTS.iter().find(|s| s.0 == sort).unwrap_or(&SORTS[0]);

    let mut rows = shelf.model().objects();
    if shelf.has("on_sale") {
        rows = rows.filter("on_sale", true);
    }
    if !q.is_empty() {
        let mut fields = vec!["name"];
        fields.extend(shelf.has("description").then_some("description"));
        rows = rows.search(&fields, q.clone());
    }
    if let Some(id) = category.filter(|_| shelf.has("category")) {
        rows = rows.filter("category", id);
    }
    let count = usize::try_from(rows.clone().count(visit.pool()).await?).unwrap_or_default();
    let pages = Paginator::new(count, PER_PAGE);
    let page = pages
        .get_page(asked_for("page").parse().unwrap_or(1))
        .number;
    rows = match sort.3 {
        true => rows.order_by_desc(sort.2),
        false => rows.order_by_asc(sort.2),
    };
    // Two products may cost the same: the key keeps the pages apart.
    if sort.2 != "id" {
        rows = rows.order_by_asc("id");
    }
    let skip = i64::try_from((page - 1) * PER_PAGE).unwrap_or_default();
    let found = rows.limit(PER_PAGE as i64).offset(skip);
    let found = found.fetch(visit.pool()).await?;
    let products: Vec<Product> = found.iter().filter_map(|r| shelf.product(r)).collect();

    let mut ctx = Context::new();
    ctx.insert("products", &products);
    ctx.insert("categories", &categories(visit.pool()).await?);
    ctx.insert("category", &category);
    ctx.insert("q", &q);
    ctx.insert("sort", sort.0);
    ctx.insert("sorts", &SORTS.map(|s| (s.0, s.1)));
    ctx.insert("count", &count);
    ctx.insert("page", &page);
    ctx.insert("last_page", &pages.num_pages());
    visit.page("list.html", ctx).await
}

#[derive(Form, Debug)]
pub struct NewReview {
    #[form(min_length = 1, max_length = 60)]
    author: String,
    #[form(min = 1, max = 5)]
    stars: i64,
    #[form(min_length = 1, max_length = 1000)]
    body: String,
}

#[derive(Serialize)]
struct Said {
    author: String,
    stars: i64,
    body: String,
    day: String,
}

/// `GET /product/{id}`
pub async fn show(visit: Visit, Path(id): Path<String>) -> Result<Response, Oops> {
    let (shelf, product) = find(&visit, &id).await?;
    let form = Words::new();
    render(&visit, &shelf, product, StatusCode::OK, &form, None).await
}

/// `POST /product/{id}/review`: a new one, or the shopper's old one again.
pub async fn review(
    visit: Visit,
    Path(id): Path<String>,
    Form(posted): Form<Words>,
) -> Result<Response, Oops> {
    let (shelf, product) = find(&visit, &id).await?;
    let back = format!("/product/{}", product.id);
    let Some(user) = visit.user_id() else {
        return Ok(Visit::sign_in_first(&back));
    };
    let posted: Words = posted.iter().map(|(k, v)| (k.clone(), clean(v))).collect();
    let new = match NewReview::parse(&posted) {
        Ok(new) => new,
        Err(errors) => {
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            return render(&visit, &shelf, product, status, &posted, Some(&errors)).await;
        }
    };
    let row = Review {
        id: Auto::Unset,
        product: product.id,
        user: ForeignKey::new(user),
        author: new.author,
        stars: new.stars,
        body: new.body,
        created_at: Auto::Unset,
    };
    Review::bulk_upsert(
        &[row],
        &["product", "user"],
        &["author", "stars", "body"],
        visit.pool(),
    )
    .await?;
    Ok(visit.say(Level::Success, "Thank you for your review.", &back))
}

/// The product on sale with this key; any other word is a 404.
async fn find(visit: &Visit, id: &str) -> Result<(Shelf, Product), Oops> {
    let gone = || Oops::missing("We do not sell this product.");
    let id: i64 = id.parse().map_err(|_| gone())?;
    let shelf = Shelf::open(visit.pool()).await?;
    let product = shelf.get(id, visit.pool()).await?;
    let product = product.filter(|p| p.on_sale).ok_or_else(gone)?;
    Ok((shelf, product))
}

async fn render(
    visit: &Visit,
    shelf: &Shelf,
    product: Product,
    status: StatusCode,
    form: &Words,
    errors: Option<&rustango::forms::FormErrors>,
) -> Result<Response, Oops> {
    let all = Review::objects().where_(Review::product.eq(product.id));
    let reviews: Vec<Said> = all
        .clone()
        .order_by(&[("id", true)])
        .limit(MAX_REVIEWS)
        .fetch(visit.pool())
        .await?
        .into_iter()
        .map(|r| Said {
            author: r.author,
            stars: r.stars,
            body: r.body,
            day: r
                .created_at
                .get()
                .map(|t| t.format("%-d %B %Y").to_string())
                .unwrap_or_default(),
        })
        .collect();
    let stars = all.avg::<f64>("stars", visit.pool()).await?;
    let sold = OrderLine::objects().where_(OrderLine::product.eq(product.id));
    let categories = categories(visit.pool()).await?;
    let category = shelf
        .has("category")
        .then(|| categories.iter().find(|c| Some(c.0) == product.category))
        .flatten();

    let mut ctx = Context::new();
    ctx.insert("category", &category);
    ctx.insert("bought_before", &sold.exists(visit.pool()).await?);
    ctx.insert("reviews", &reviews);
    ctx.insert("average", &stars.map(|s| format!("{s:.1}")));
    ctx.insert("form", form);
    ctx.insert("errors", &errors.map(said).unwrap_or_default());
    ctx.insert("product", &product);
    visit.page_with(status, "product.html", ctx).await
}
