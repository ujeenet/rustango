//! The tables. Each tenant has its own copy.

use rustango::prelude::*;
use rustango::sql::ForeignKey;

#[derive(Model, Debug, Clone)]
#[rustango(table = "author", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 80)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "article", display = "title")]
pub struct Article {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// Unique, so the error page has something to break.
    #[rustango(max_length = 80, unique)]
    pub slug: String,
    #[rustango(max_length = 120)]
    pub title: String,
    pub body: String,
    pub author: ForeignKey<Author>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "comment", display = "text")]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub article: ForeignKey<Article>,
    #[rustango(max_length = 200)]
    pub text: String,
}
