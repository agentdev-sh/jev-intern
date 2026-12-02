use std::sync::OnceLock;

use regex::Regex;

/// A small, safe arithmetic evaluator: hand-written recursive-descent parser over a fixed grammar.
///
/// Grammar:
///   expr    := term (('+'|'-') term)*
///   term    := unary (('*'|'/'|'x'|implicit) unary)*
///   unary   := ('+'|'-') unary | power
///   power   := primary ('^' unary)?
///   primary := number '%'? | '(' expr ')' '%'? | '√' unary | 'sqrt' '(' expr ')' '%'?
/// Also accepts natural forms such as `15% of 240`, `calc 2+2`, `= 3*4`.
pub struct Calculator;

#[derive(Debug, Clone, PartialEq)]
pub struct Evaluation {
    pub expression: String,
    pub value: f64,
}

impl Evaluation {
    pub fn formatted(&self) -> String {
        Calculator::format(self.value)
    }
}

fn percent_of_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"%\s*of\s+").expect("valid regex"))
}

impl Calculator {
    pub fn evaluate(raw: &str) -> Option<Evaluation> {
        if raw.len() > 4096 {
            return None;
        }
        let mut text = raw.trim().to_lowercase();
        let mut explicit = false;
        if let Some(rest) = text.strip_prefix('=') {
            text = rest.to_string();
            explicit = true;
        } else {
            for prefix in ["calculate", "calc"] {
                if let Some(rest) = text.strip_prefix(prefix) {
                    if rest.chars().next().is_some_and(char::is_whitespace) {
                        text = rest.to_string();
                        explicit = true;
                        break;
                    }
                }
            }
        }
        text = text.replace("percent", "%");
        text = percent_of_re().replace_all(&text, "%*").into_owned();
        text = text.replace('−', "-").replace('×', "*").replace('÷', "/");
        if !text.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        if !explicit && !text.chars().any(|c| "+-*/^%x(√e".contains(c)) {
            return None;
        }
        let chars: Vec<char> = text.chars().collect();
        let mut parser = Parser::new(&chars);
        let value = parser.parse_expression()?;
        parser.skip_whitespace();
        if !parser.at_end() || !value.is_finite() {
            return None;
        }
        Some(Evaluation {
            expression: raw.trim().to_string(),
            value,
        })
    }

    pub fn format(value: f64) -> String {
        if !value.is_finite() {
            return "Undefined".to_string();
        }
        // Normalize -0.0 to 0.0
        let value = if value == 0.0 { 0.0 } else { value };
        if value == value.round() && value.abs() < 1e15 {
            return format!("{}", value as i64);
        }
        if value.abs() < 0.000_001 || value.abs() >= 1e15 {
            return format!("{value}");
        }
        let formatted = format!("{value:.6}");
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        if trimmed == "-0" {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

struct Parser<'a> {
    chars: &'a [char],
    position: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(chars: &'a [char]) -> Self {
        Self {
            chars,
            position: 0,
            depth: 0,
        }
    }

    fn at_end(&self) -> bool {
        self.position >= self.chars.len()
    }

    fn current(&self) -> Option<char> {
        self.chars.get(self.position).copied()
    }

    fn parse_expression(&mut self) -> Option<f64> {
        let mut value = self.parse_term()?;
        while let Some(op) = self.current() {
            if op != '+' && op != '-' {
                break;
            }
            self.position += 1;
            let rhs = self.parse_term()?;
            value = if op == '+' { value + rhs } else { value - rhs };
            if !value.is_finite() {
                return None;
            }
        }
        Some(value)
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut value = self.parse_unary()?;
        while let Some(op) = self.current() {
            if !(op == '*'
                || op == '/'
                || op == 'x'
                || op == '('
                || op == '√'
                || self.matches("sqrt"))
            {
                break;
            }
            if op == '*' || op == '/' || op == 'x' {
                self.position += 1;
            }
            let rhs = self.parse_unary()?;
            if op == '/' {
                if rhs == 0.0 {
                    return None;
                }
                value /= rhs;
            } else {
                value *= rhs;
            }
            if !value.is_finite() {
                return None;
            }
        }
        Some(value)
    }

    fn parse_unary(&mut self) -> Option<f64> {
        if self.depth >= 64 {
            return None;
        }
        self.depth += 1;
        let result = (|| {
            self.skip_whitespace();
            if let Some(c) = self.current() {
                if c == '-' || c == '+' {
                    let negative = c == '-';
                    self.position += 1;
                    let inner = self.parse_unary()?;
                    return Some(if negative { -inner } else { inner });
                }
            }
            self.parse_power()
        })();
        self.depth -= 1;
        result
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_primary()?;
        if self.current() == Some('^') {
            self.position += 1;
            let exponent = self.parse_unary()?;
            let value = base.powf(exponent);
            return value.is_finite().then_some(value);
        }
        Some(base)
    }

    fn parse_primary(&mut self) -> Option<f64> {
        if self.current() == Some('(') {
            self.position += 1;
            let inner = self.parse_expression()?;
            if self.current() != Some(')') {
                return None;
            }
            self.position += 1;
            return Some(self.apply_percent(inner));
        }
        if self.current() == Some('√') {
            self.position += 1;
            let inner = self.parse_unary()?;
            if inner < 0.0 {
                return None;
            }
            return Some(inner.sqrt());
        }
        if self.matches("sqrt") {
            self.position += 4;
            self.skip_whitespace();
            if self.current() != Some('(') {
                return None;
            }
            self.position += 1;
            let inner = self.parse_expression()?;
            if self.current() != Some(')') || inner < 0.0 {
                return None;
            }
            self.position += 1;
            return Some(self.apply_percent(inner.sqrt()));
        }

        let start = self.position;
        while let Some(c) = self.current() {
            if c.is_ascii_digit() || c == '.' || c == ',' {
                self.position += 1;
            } else {
                break;
            }
        }
        let mantissa: String = self.chars[start..self.position].iter().collect();
        let parts: Vec<&str> = mantissa.split('.').collect();
        if parts.len() > 2 || !mantissa.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        let groups: Vec<&str> = parts[0].split(',').collect();
        if groups.len() > 1 {
            if !(1..=3).contains(&groups[0].len())
                || !groups
                    .iter()
                    .all(|g| !g.is_empty() && g.chars().all(|c| c.is_ascii_digit()))
                || !groups.iter().skip(1).all(|g| g.len() == 3)
            {
                return None;
            }
        }
        if parts.len() == 2 && !parts[1].chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if self.current() == Some('e') {
            self.position += 1;
            if matches!(self.current(), Some('+') | Some('-')) {
                self.position += 1;
            }
            let exp_start = self.position;
            while self.current().is_some_and(|c| c.is_ascii_digit()) {
                self.position += 1;
            }
            if self.position == exp_start {
                return None;
            }
        }
        let token: String = self.chars[start..self.position]
            .iter()
            .filter(|&&c| c != ',')
            .collect();
        let number: f64 = token.parse().ok()?;
        if !number.is_finite() {
            return None;
        }
        Some(self.apply_percent(number))
    }

    fn apply_percent(&mut self, value: f64) -> f64 {
        self.skip_whitespace();
        if self.current() == Some('%') {
            self.position += 1;
            self.skip_whitespace();
            return value / 100.0;
        }
        value
    }

    fn skip_whitespace(&mut self) {
        while self.current().is_some_and(char::is_whitespace) {
            self.position += 1;
        }
    }

    fn matches(&self, literal: &str) -> bool {
        let needed: Vec<char> = literal.chars().collect();
        if self.position + needed.len() > self.chars.len() {
            return false;
        }
        self.chars[self.position..self.position + needed.len()] == needed[..]
    }
}
