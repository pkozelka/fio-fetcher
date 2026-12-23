//! Conservative Fio summary parsing. Compare integer hundredths, never floats.
//! No amount, currency or page text is included in diagnostics.
use super::*;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Summary {
    currency: [u8; 3],
    opening: i128,
    closing: i128,
    credit: Option<i128>,
    debit: Option<i128>,
}

fn minor(text: &str) -> Option<i128> {
    static MONEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(-?)([0-9]{1,3}(?:[ \x{a0}\x{202f}][0-9]{3})+|[0-9]+)[,.]([0-9]{2})$")
            .unwrap()
    });
    let fields = MONEY.captures(text)?;
    let whole = fields[2]
        .split_whitespace()
        .collect::<String>()
        .parse::<i128>()
        .ok()?;
    let value = whole
        .checked_mul(100)?
        .checked_add(fields[3].parse().ok()?)?;
    Some(if &fields[1] == "-" { -value } else { value })
}

fn field<'a>(header: &'a str, label: &str) -> Option<&'a str> {
    let mut hits = header.lines().filter_map(|line| {
        let rest = line.trim().strip_prefix(label)?;
        if !rest.starts_with([':', ' ', '\t']) {
            return None;
        }
        let value = rest.trim_start().trim_start_matches(':').trim();
        // A foreign-currency statement can also display an indicative CZK balance.
        if label == "Nový zůstatek" && value.starts_with("v CZK") {
            return None;
        }
        Some(value)
    });
    let first = hits.next()?;
    hits.next().is_none().then_some(first)
}

impl Summary {
    pub(super) fn parse(header: &str) -> Option<Self> {
        let currency = match field(header, "Měna účtu")? {
            "Kč" => "CZK",
            s if s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase()) => s,
            _ => return None,
        };
        let amount = |label| minor(field(header, label)?);
        Some(Self {
            currency: currency.as_bytes().try_into().ok()?,
            opening: amount("Starý zůstatek")?,
            closing: amount("Nový zůstatek")?,
            credit: amount("Suma příjmů"),
            debit: amount("Suma výdajů"),
        })
    }
    fn arithmetic(self) -> Option<bool> {
        let credit = self.credit?;
        let debit = self.debit?;
        if credit < 0 || debit > 0 {
            return None;
        }
        Some(self.opening.checked_add(credit)?.checked_add(debit)? == self.closing)
    }
    fn zero(self) -> Option<bool> {
        self.arithmetic()?
            .then_some(self.credit? == 0 && self.debit? == 0)
    }
}

type Periods = BTreeMap<(Date, Date), Option<Summary>>;

pub(super) fn flows(periods: &Periods, m: Date, end: Date) -> &'static str {
    let mut zero = false;
    let mut nonzero = false;
    for (&(a, b), summary) in periods {
        if a > m || end > b {
            continue;
        }
        match summary.and_then(Summary::zero) {
            Some(true) => zero = true,
            // A nonzero total over several months cannot be assigned to any one month.
            Some(false) if a == m && b == end => nonzero = true,
            _ => {}
        }
    }
    match (zero, nonzero) {
        (true, true) => "conflict",
        (true, false) => "zero",
        (false, true) => "nonzero",
        _ => "unknown",
    }
}

fn continuity(periods: &Periods, start: Date, current: Option<Summary>) -> &'static str {
    let Some(current) = current else {
        return "unknown";
    };
    let mut adjacent = periods
        .iter()
        .filter(|((_, end), _)| end.succ_opt() == Some(start));
    let Some((_, previous)) = adjacent.next() else {
        return "no_adjacent_statement";
    };
    if adjacent.next().is_some() {
        return "ambiguous";
    }
    let Some(previous) = previous else {
        return "unknown";
    };
    if previous.currency != current.currency {
        return "different_currency";
    }
    if previous.closing == current.opening {
        "match"
    } else {
        "mismatch"
    }
}

pub(super) fn checks(periods: &Periods, first: Date, day: Date) -> Vec<Value> {
    let cutoff = day.with_day(1).unwrap();
    periods
        .iter()
        .filter(|((_, end), _)| *end >= first && *end < cutoff)
        .map(|(&(start, end), &summary)| {
            let arithmetic = match summary.and_then(Summary::arithmetic) {
                Some(true) => "match",
                Some(false) => "mismatch",
                None => "unknown",
            };
            json!({"start": start, "end": end, "arithmetic": arithmetic,
                   "continuity": continuity(periods, start, summary)})
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn date(s: &str) -> Date {
        s.parse().unwrap()
    }
    fn header(open: &str, credit: &str, debit: &str, close: &str) -> String {
        format!(
            "Měna účtu  Kč\nStarý zůstatek  {open}\nSuma příjmů  {credit}\nSuma výdajů  {debit}\nNový zůstatek  {close}"
        )
    }
    #[test]
    fn exact_arithmetic_and_offsetting_flows() {
        let text = header(
            "9 007 199 254 740 993,01",
            "0,01",
            "-0,01",
            "9 007 199 254 740 993,01",
        );
        let s = Summary::parse(&text).unwrap();
        assert_eq!(s.arithmetic(), Some(true));
        assert_eq!(s.zero(), Some(false));
        assert_eq!(
            Summary {
                closing: s.closing + 1,
                ..s
            }
            .arithmetic(),
            Some(false)
        );
        assert!(Summary::parse(&(text + "\nStarý zůstatek 0,00")).is_none());
        for malformed in ["12 34,56", "0,001", "1e3", "--5,00", "1.000,00"] {
            assert_eq!(minor(malformed), None)
        }
    }
    #[test]
    fn adjacent_only_and_no_currency_conversion() {
        let mut periods = Periods::new();
        let s = Summary::parse(&header("5,00", "0,00", "0,00", "5,00")).unwrap();
        periods.insert((date("2024-01-01"), date("2024-01-31")), Some(s));
        let feb = date("2024-02-01");
        assert_eq!(continuity(&periods, feb, Some(s)), "match");
        assert_eq!(
            continuity(&periods, feb, Some(Summary { opening: 501, ..s })),
            "mismatch"
        );
        assert_eq!(
            continuity(
                &periods,
                feb,
                Some(Summary {
                    currency: *b"USD",
                    ..s
                })
            ),
            "different_currency"
        );
        assert_eq!(
            continuity(&periods, date("2024-03-01"), Some(s)),
            "no_adjacent_statement"
        );
        assert_eq!(flows(&periods, feb, last(feb)), "unknown");
    }
}
