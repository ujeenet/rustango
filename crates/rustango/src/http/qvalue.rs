//! The `q=` weight of `Accept`-style headers.

/// The weight among one item's `;` parameters, in thousandths, the precision
/// RFC 9110 allows. The name is read in any case; a missing or unusable
/// weight, such as `q=NaN`, is 1.
pub(crate) fn q_thousandths<'a>(params: impl IntoIterator<Item = &'a str>) -> u16 {
    params
        .into_iter()
        .filter_map(|p| p.split_once('='))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
        .find_map(|(_, q)| q.trim().parse::<f32>().ok().filter(|q| q.is_finite()))
        .map_or(1000, |q| (q.clamp(0.0, 1.0) * 1000.0).round() as u16)
}

#[cfg(test)]
mod tests {
    use super::q_thousandths;

    #[test]
    fn weights_are_read_one_way() {
        let q = |params: &str| q_thousandths(params.split(';'));
        assert_eq!(q(""), 1000);
        assert_eq!(q("q=0.5"), 500);
        assert_eq!(q(" Q = 0.123"), 123);
        assert_eq!(q("level=1;q=0"), 0);
        assert_eq!(q("q=NaN"), 1000);
        assert_eq!(q("q=7"), 1000);
    }
}
