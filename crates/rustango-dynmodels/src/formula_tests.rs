//! Formulas without a database: text, data and types.

use super::*;
use crate::formula;

fn id(name: &str) -> DynIdent {
    DynIdent::new(name).unwrap()
}

fn parse(text: &str) -> DynExpr {
    DynExpr::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn sales() -> DynModelSpec {
    let col = |n: &str, ty| DynColumn::new(id(n), ty);
    DynModelSpec::new(
        id("dyn_sales"),
        vec![
            DynColumn::id(id("id")),
            col("price", DynType::Decimal).decimal(10, 2),
            col("qty", DynType::I32),
            col("weight", DynType::F64),
            col("name", DynType::String).max_length(40),
            col("note", DynType::String),
            col("paid", DynType::Bool),
            col("day", DynType::Date),
            col("at", DynType::DateTime),
            col("extra", DynType::Json),
        ],
    )
}

fn gives(text: &str) -> String {
    match parse(text).result(&sales()) {
        Ok(is) => is.to_string(),
        Err(e) => e.to_string(),
    }
}

/// Text, data and JSON are three forms of one formula.
#[test]
fn text_and_data_are_one_formula() {
    for (text, back) in [
        ("price * qty", "price * qty"),
        ("a-(b-c)-d", "a - (b - c) - d"),
        ("(a + b) * c / d % 2", "(a + b) * c / d % 2"),
        ("a + b * c", "a + b * c"),
        ("-5 - -1.50", "-5 - -1.50"),
        ("-(a)", "0 - a"),
        ("2.0 * 1.5e3", "2.0 * 1.5e3"),
        (
            "concat(name, \"it's\", 'it''s')",
            "concat(name, 'it''s', 'it''s')",
        ),
        ("`null` + `if`", "`null` + `if`"),
        ("ROUND(price, 1)", "round(price, 1)"),
        ("date( '2026-01-31' )", "date('2026-01-31')"),
        ("date(at)", "date(at)"),
        ("if(paid, 1, a>=b, 2)", "if(paid = true, 1, a >= b, 2)"),
        (
            "if(a is not null AND not (b=1 or c<>2), 1, 0)",
            "if(a is not null and not (b = 1 or c <> 2), 1, 0)",
        ),
    ] {
        let e = parse(text);
        assert_eq!(e.to_string(), back, "{text}");
        assert_eq!(parse(back), e, "{text}");
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<DynExpr>(&json).unwrap(), e);
    }
    let product = DynExpr::column(id("price")).math(DynMathOp::Mul, DynExpr::column(id("qty")));
    assert_eq!(parse("price * qty"), product);
    let at = "datetime('2026-01-31T10:00:00+00:00')";
    assert_eq!(parse(at).to_string(), at);
}

/// A wrong text names the place of the mistake.
#[test]
fn a_wrong_text_says_where() {
    for (text, at, why) in [
        ("price * ", 9, "expected a column or a value, found the end"),
        ("price qty", 7, "expected a sign such as `+`, found `qty`"),
        ("sum(price)", 1, "there is no function `sum`"),
        ("round(price", 12, "expected `)`, found the end"),
        ("round(", 7, "expected a column or a value, found the end"),
        ("price; drop table x", 6, "`;` has no meaning here"),
        ("'open", 1, "the ' is not closed"),
        (
            "price > 5",
            1,
            "a condition stands where a value should: use `if(…)`",
        ),
        (
            "1 + (price > 5)",
            5,
            "a condition stands where a value should: use `if(…)`",
        ),
        ("date('soon')", 1, "'soon' is no date"),
        (
            "99999999999999999999",
            1,
            "`99999999999999999999` is no number, or too large",
        ),
        ("a__b", 1, "`a__b` is no name of a column"),
        ("null", 1, "write `is null`, or `nullif(a, b)`"),
    ] {
        match DynExpr::parse(text) {
            Err(DynModelError::Formula { at: a, why: w }) => assert_eq!((a, w.as_str()), (at, why)),
            other => panic!("{text}: {other:?}"),
        }
    }
    assert!(DynExpr::parse(&"(".repeat(3000)).is_err());
    assert!(DynExpr::parse(&"-a".repeat(3000)).is_err());
    assert!(DynCondition::parse(&"not ".repeat(900)).is_err());
    assert!(DynCondition::parse("price + 1").is_err());
}

#[test]
fn a_formula_knows_its_type() {
    for (text, is) in [
        ("qty", "I32"),
        ("qty + 1", "I64"),
        ("price * qty", "Decimal(20, 2)"),
        ("price * 1.075", "Decimal(14, 5)"),
        ("price * 12", "Decimal(12, 2)"),
        ("price + 1.5", "Decimal(11, 2)"),
        ("price / qty", "Decimal(28, 10)"),
        ("round(price / qty, 2)", "Decimal(21, 2)"),
        ("price * weight", "F64"),
        ("qty % 3", "I64"),
        ("upper(name)", "String(40)"),
        ("concat(name, '-', qty)", "String(61)"),
        ("concat(name, note)", "String"),
        ("substr(note, 1, 3)", "String(3)"),
        ("replace(name, ' ', '')", "String(40)"),
        ("replace(name, 'a', note)", "String"),
        ("text(qty)", "String(20)"),
        ("year(at)", "I32"),
        ("start_of_month(at)", "Date"),
        ("coalesce(day, '2026-01-01')", "Date"),
        ("if(price > 100, 'big', 'small')", "String(5)"),
        ("if(paid, price, 0)", "Decimal(21, 2)"),
        ("if(day >= '2026-01-01', true, false)", "Bool"),
        ("nullif(qty, 0)", "I32"),
    ] {
        assert_eq!(gives(text), is, "{text}");
    }
}

#[test]
fn a_formula_of_wrong_types_is_refused() {
    for (text, why) in [
        ("pric * qty", "there is no column `pric`"),
        (
            "name + 'x'",
            "it calculates with text: join texts with `concat(a, b)`",
        ),
        ("day - 1", "it calculates with a date"),
        ("price % 2", "`%` takes only whole numbers"),
        ("upper(qty)", "`upper` takes text, not a number"),
        ("year(name)", "`year` takes a date, not text"),
        ("hour(day)", "`hour` takes a date and time, not a date"),
        ("text(price)", "`text` takes a whole number, not a number"),
        (
            "round(price, qty)",
            "value 2 of `round` must be a plain number from 0 to 12",
        ),
        (
            "substr(name, 0, 3)",
            "value 2 of `substr` must be a plain number from 1 to 16383",
        ),
        ("lower(name, 1)", "`lower` takes 1 values, not 2"),
        (
            "coalesce(qty, 'none')",
            "`coalesce` mixes a number and text",
        ),
        (
            "start_of_year(coalesce(start_of_month(day), day))",
            "`start_of_month` cannot stand inside `start_of_year`: put it in a column of its own",
        ),
        ("if(name > 5, 1, 2)", "the value does not fit `name`"),
        (
            "if(price > name, 1, 2)",
            "`the comparison` mixes a number and text",
        ),
        (
            "coalesce(extra, 1)",
            "`extra` is JSON or binary, which no formula reads",
        ),
    ] {
        assert_eq!(gives(text), format!("table `dyn_sales`: {why}"), "{text}");
    }
    let long = vec!["qty"; 101].join(" + ");
    assert!(gives(&long).contains("too long"), "{long}");
}

/// What the depth limit lets in, a row of the registry gives back.
#[test]
fn the_deepest_formula_reads_back_from_its_json() {
    let mut text = "1".to_owned();
    while let Ok(e) = DynExpr::parse(&format!("if(paid, {text})")) {
        if e.result(&sales()).is_err() {
            break;
        }
        text = e.to_string();
    }
    let e = parse(&text);
    assert!(text.matches("if(").count() > 10, "{text}");
    let column = DynColumn {
        generated: Some(e),
        ..DynColumn::new(id("deep"), DynType::I64)
    };
    let spec = DynModelSpec::new(id("dyn_deep"), vec![column]);
    let pending = serde_json::json!({"old": spec, "new": spec}).to_string();
    serde_json::from_str::<serde_json::Value>(&pending).unwrap();
}

fn own(name: &str, args: Vec<DynArg>, text: &str) -> Result<DynFormula, DynModelError> {
    DynFormula::new(id(name), args, parse(text))
}

fn margin() -> DynFormula {
    let money = |n| DynArg::decimal(id(n), 10, 2);
    own("margin", vec![money("a"), money("b")], "a - b").unwrap()
}

/// A formula with a name is called like any function and typed by its values.
#[test]
fn a_formula_of_ones_own_is_called_by_name() {
    let twice = own("twice", vec![DynArg::new(id("n"), DynType::I64)], "n + n").unwrap();
    let start = own(
        "since",
        vec![DynArg::new(id("d"), DynType::Date)],
        "year(d)",
    )
    .unwrap();
    let short = own(
        "short",
        vec![DynArg::new(id("t"), DynType::String)],
        "substr(t, 1, 3)",
    );
    let all: DynFormulas = [margin(), twice, start, short.unwrap()]
        .into_iter()
        .collect();
    for (text, is) in [
        ("margin(price, 5)", "Decimal(11, 2)"),
        ("margin(price * 1.075, price)", "Decimal(12, 2)"),
        ("margin(qty, price) * 2", "Decimal(14, 2)"),
        ("twice(qty)", "I64"),
        ("twice(twice(qty) + 1)", "I64"),
        ("since(day)", "I32"),
        ("since('2026-01-31')", "I32"),
        ("short(name)", "String(3)"),
        ("if(twice(qty) > 3, 1, 0)", "I64"),
    ] {
        let e = all.parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(e.to_string(), text);
        assert_eq!(e.result(&sales()).unwrap().to_string(), is, "{text}");
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<DynExpr>(&json).unwrap(), e);
    }
    // The columns it reads are those of its values, and a rename changes no more.
    let mut e = all.parse("margin(price, a)").unwrap();
    assert_eq!(e.columns(), [&id("price"), &id("a")]);
    e.rename_column(&id("a"), &id("c"));
    assert_eq!(e.to_string(), "margin(price, c)");
    assert_eq!(all.get("margin").unwrap(), &margin());

    for (text, why) in [
        ("margin(price)", "`margin` takes 2 values, not 1"),
        (
            "margin(weight, price)",
            "in `margin`: argument `a` takes Decimal(10, 2), not F64",
        ),
        (
            "margin(name, price)",
            "in `margin`: argument `a` takes Decimal(10, 2), not String(40)",
        ),
        (
            "margin(cost, price)",
            "in `margin`: there is no column `cost`",
        ),
        (
            "twice(price)",
            "in `twice`: argument `n` takes I64, not Decimal(10, 2): use `floor` or `ceil`",
        ),
        (
            "twice(1.5)",
            "in `twice`: argument `n` takes I64, not Decimal(2, 1): use `floor` or `ceil`",
        ),
        (
            "since(at)",
            "in `since`: argument `d` takes Date, not DateTime",
        ),
        (
            "since('soon')",
            "in `since`: argument `d` takes Date, not String(4)",
        ),
    ] {
        let e = all.parse(text).unwrap().result(&sales()).unwrap_err();
        assert_eq!(e.to_string(), format!("table `dyn_sales`: {why}"), "{text}");
    }
    assert!(DynExpr::parse("margin(price, 1)").is_err());
}

/// A formula that doubles its value ends at the limit, however short it reads.
#[test]
fn formulas_in_formulas_have_an_end() {
    let n = || vec![DynArg::new(id("n"), DynType::I64)];
    let mut f = own("f0", n(), "n + n").unwrap();
    for i in 1..20 {
        let inner = f.of(vec![parse("n")]);
        let twice = inner.clone().math(DynMathOp::Add, inner);
        match DynFormula::new(id(&format!("f{i}")), n(), twice) {
            Ok(next) => f = next,
            Err(e) => {
                assert!(e.to_string().contains("too long") && i < 8, "{i}: {e}");
                return;
            }
        }
    }
    panic!("no end");
}

#[test]
fn a_wrong_formula_of_ones_own_is_refused() {
    let whole = |n| DynArg::new(id(n), DynType::I64);
    for (name, args, text, why) in [
        ("round", vec![whole("n")], "n", "another meaning"),
        ("if", vec![whole("n")], "n", "another meaning"),
        ("sum", vec![whole("n")], "n", "another meaning"),
        ("Big", vec![whole("n")], "n", "lowercase"),
        ("f", vec![], "1", "1 to 10 arguments"),
        ("f", vec![whole("n"), whole("n")], "n", "there twice"),
        ("f", vec![whole("n"), whole("m")], "n", "`m` is not used"),
        (
            "f",
            vec![whole("n")],
            "n + price",
            "there is no column `price`",
        ),
        (
            "f",
            vec![whole("n")],
            "n + t.price",
            "there is no column `t.price`",
        ),
        (
            "f",
            vec![DynArg::new(id("n"), DynType::I32)],
            "n",
            "I64 or F64",
        ),
        (
            "f",
            vec![DynArg::new(id("n"), DynType::Json)],
            "n",
            "no formula reads",
        ),
        (
            "f",
            vec![DynArg::new(id("n"), DynType::Decimal)],
            "n",
            "digits",
        ),
    ] {
        let e = own(name, args, text).unwrap_err().to_string();
        assert!(e.contains(why), "{name}, {text}: {e}");
    }
    let itself = margin().of(vec![parse("n"), parse("n")]);
    let e = DynFormula::new(id("margin"), vec![whole("n")], itself).unwrap_err();
    assert!(e.to_string().contains("uses itself"), "{e}");
}

/// What does not fit the table is told at the innermost piece that is wrong.
#[test]
fn a_wrong_piece_has_its_place() {
    use crate::text::Asked;
    let spec = sales();
    let fits = |piece: Asked<'_>| {
        let source = |join: Option<&str>, n: &str| spec.source(join, n);
        match piece {
            Asked::Value(e) => formula::lower(e, &source).map(|_| ()),
            Asked::Test(c) => formula::lower_condition(c, &source).map(|_| ()),
        }
    };
    let value = |text: &str| match DynExpr::read(text, &fits) {
        Err(DynModelError::Formula { at, .. }) => at,
        other => panic!("{text}: {other:?}"),
    };
    assert_eq!(value("price * nope"), 9);
    assert_eq!(value("1 + round(price * nope, 2)"), 19);
    assert_eq!(value("price + (qty * 'a')"), 16);
    assert_eq!(value("nope + nope"), 1);
    assert_eq!(value("if(nope > 1, 1, 2)"), 4);
    assert_eq!(value("price *"), 8);
    assert!(DynExpr::read("price * qty", &fits).is_ok());
    let test = DynCondition::read("price > 0 and qty < nope", &fits);
    assert!(
        matches!(test, Err(DynModelError::Formula { at: 21, .. })),
        "{test:?}"
    );
}
