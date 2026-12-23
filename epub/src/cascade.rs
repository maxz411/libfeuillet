//! Selector matching and cascade order.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

use simplecss::{AttributeOperator, Declaration, PseudoClass, Selector};

use crate::css::{self, Item};
use crate::dom::{Data, Dom, Id};

/// Where a declaration comes from, lowest priority first for normal
/// declarations.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Origin {
    UserAgent,
    /// Presentational attributes (`width`, `align`, `dir`).
    Hint,
    Author,
    /// A `style` attribute.
    Inline,
}

pub struct Rule<'a> {
    pub selector: Selector<'a>,
    pub declarations: Vec<Declaration<'a>>,
    pub origin: Origin,
    pub specificity: [u8; 3],
    pub order: u32,
}

/// Rules by what they need of an element, so each is tried only on those it
/// may match.
#[derive(Default)]
struct Rules<'a> {
    classes: HashMap<String, Vec<Rule<'a>>>,
    /// By lowercase local name.
    names: HashMap<String, Vec<Rule<'a>>>,
    others: Vec<Rule<'a>>,
}

impl<'a> Rules<'a> {
    fn add(&mut self, rule: Rule<'a>) {
        let probe = Probe::default();
        rule.selector.matches(&&probe);
        let rules = if let Some(class) = probe.class.take() {
            self.classes.entry(class).or_default()
        } else if let Some(name) = probe.name.take() {
            self.names.entry(name).or_default()
        } else {
            &mut self.others
        };
        rules.push(rule);
    }

    fn matching<'b, 'e>(&'b self, element: El<'e>) -> impl Iterator<Item = &'b Rule<'a>> {
        let data = element.dom.element(element.id);
        let classes = data
            .and_then(|e| e.attr("class"))
            .into_iter()
            .flat_map(str::split_ascii_whitespace)
            .filter_map(|class| self.classes.get(class));
        let names = data.and_then(|e| {
            let name = e.local();
            self.names.get(name).or_else(|| {
                let mixed = name.bytes().any(|b| b.is_ascii_uppercase());
                mixed.then(|| self.names.get(&name.to_ascii_lowercase()))?
            })
        });
        classes
            .chain(names)
            .flatten()
            .chain(&self.others)
            .filter(move |rule| rule.selector.matches(&element))
    }
}

/// Notes what a selector asks of the element it is for.
#[derive(Default)]
struct Probe {
    class: RefCell<Option<String>>,
    name: RefCell<Option<String>>,
}

impl simplecss::Element for &Probe {
    fn parent_element(&self) -> Option<Self> {
        None
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        None
    }

    fn has_local_name(&self, name: &str) -> bool {
        *self.name.borrow_mut() = Some(name.to_ascii_lowercase());
        true
    }

    fn attribute_matches(&self, name: &str, operator: AttributeOperator<'_>) -> bool {
        if let ("class", AttributeOperator::Contains(class)) = (name, operator) {
            *self.class.borrow_mut() = Some(class.to_owned());
        }
        true
    }

    fn pseudo_class_matches(&self, _: PseudoClass<'_>) -> bool {
        true
    }
}

/// The rules that apply to one document.
pub struct Cascade<'a> {
    rules: Rules<'a>,
}

/// The built-in stylesheet for HTML elements.
const USER_AGENT: &str = r#"
html, body, div, p, address, blockquote, figure, figcaption, center, dl, dd, dt,
fieldset, form, header, footer, section, article, aside, nav, main, hgroup,
h1, h2, h3, h4, h5, h6, ol, ul, menu, dir, pre, hr, legend, details, summary,
noscript, listing, xmp, plaintext, search, optgroup { display: block }
li { display: list-item }
head, script, style, title, meta, link, template, base, datalist, param, area,
rp, rt, colgroup, col, [hidden] { display: none }
table { display: table; border-collapse: separate }
caption { display: table-caption; text-align: center }
thead { display: table-header-group }
tbody { display: table-row-group }
tfoot { display: table-footer-group }
tr { display: table-row }
thead, tbody, tfoot, tr { vertical-align: middle }
td, th { display: table-cell; padding: 1px }
th { font-weight: bold; text-align: center }
p { margin: 1em 0 }
blockquote, figure { margin: 1em 40px }
h1 { font-size: 2em; margin: 0.67em 0 }
h2 { font-size: 1.5em; margin: 0.83em 0 }
h3 { font-size: 1.17em; margin: 1em 0 }
h4 { margin: 1.33em 0 }
h5 { font-size: 0.83em; margin: 1.67em 0 }
h6 { font-size: 0.67em; margin: 2.33em 0 }
h1, h2, h3, h4, h5, h6 { font-weight: bold; page-break-after: avoid; page-break-inside: avoid }
pre, code, kbd, samp, tt, listing, xmp, plaintext { font-family: monospace }
pre, listing, xmp, plaintext { white-space: pre; margin: 1em 0 }
b, strong { font-weight: bold }
i, em, cite, var, dfn, address { font-style: italic }
u, ins { text-decoration: underline }
s, strike, del { text-decoration: line-through }
small { font-size: smaller }
big { font-size: larger }
sub { vertical-align: sub; font-size: smaller }
sup { vertical-align: super; font-size: smaller }
ul, ol, menu, dir { margin: 1em 0; padding-left: 40px }
ul, menu, dir { list-style-type: disc }
ol { list-style-type: decimal }
ul ul, ol ul, ul menu, ol menu { list-style-type: circle }
ul ul ul, ul ol ul, ol ul ul, ol ol ul { list-style-type: square }
ul ul, ul ol, ol ul, ol ol { margin-top: 0; margin-bottom: 0 }
dl { margin: 1em 0 }
dd { margin-left: 40px }
hr { border-top: 1px solid #808080; margin: 0.5em 0 }
center { text-align: center }
mark { background-color: #ffff00 }
"#;

fn user_agent() -> &'static Rules<'static> {
    static RULES: OnceLock<Rules<'static>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut rules = Rules::default();
        add_rules(USER_AGENT, Origin::UserAgent, &mut 0, &mut rules);
        rules
    })
}

/// Parses ordinary rules (no at-rules) onto `rules`.
fn add_rules<'a>(text: &'a str, origin: Origin, order: &mut u32, rules: &mut Rules<'a>) {
    let mut items = Vec::new();
    css::split(text, &mut items);
    for item in items {
        let Item::Rules(chunk) = item else { continue };
        let Some((selectors, body)) = css::rule_parts(chunk) else {
            continue;
        };
        let declarations = css::declarations(body);
        if declarations.is_empty() {
            continue;
        }
        for selector in selectors.into_iter().filter_map(Selector::parse) {
            rules.add(Rule {
                specificity: selector.specificity(),
                selector,
                declarations: declarations.clone(),
                origin,
                order: *order,
            });
            *order += 1;
        }
    }
}

impl<'a> Cascade<'a> {
    /// The rules of these author stylesheets, in order (imports already
    /// expanded in place).
    pub fn new(sheets: &'a [String]) -> Self {
        let mut rules = Rules::default();
        let mut order = 0;
        for sheet in sheets {
            add_rules(sheet, Origin::Author, &mut order, &mut rules);
        }
        Self { rules }
    }

    /// The declarations that apply to an element, in cascade order (last
    /// wins): matching rules, then `hints` and `inline` (its `style`
    /// attribute), sorted by importance, origin, specificity and order.
    pub fn declarations<'b>(
        &'b self,
        dom: &Dom,
        id: Id,
        hints: &'b [Declaration<'b>],
        inline: &'b [Declaration<'b>],
    ) -> Vec<&'b Declaration<'b>> {
        let element = El { dom, id };
        let mut matched: Vec<(u8, [u8; 3], u32, &Declaration)> = Vec::new();
        let mut add = |origin: Origin, specificity, order, d: &'b Declaration<'b>| {
            let level = match (d.important, origin) {
                (false, o) => o as u8,
                (true, Origin::Author | Origin::Hint) => 4,
                (true, Origin::Inline) => 5,
                (true, Origin::UserAgent) => 6,
            };
            matched.push((level, specificity, order, d));
        };
        let rules = user_agent().matching(element);
        for rule in rules.chain(self.rules.matching(element)) {
            for d in &rule.declarations {
                add(rule.origin, rule.specificity, rule.order, d);
            }
        }
        for d in hints {
            add(Origin::Hint, [0; 3], 0, d);
        }
        for d in inline {
            add(Origin::Inline, [0; 3], 0, d);
        }
        matched.sort_by_key(|&(level, specificity, order, _)| (level, specificity, order));
        matched.into_iter().map(|(.., d)| d).collect()
    }
}

#[derive(Clone, Copy)]
struct El<'a> {
    dom: &'a Dom,
    id: Id,
}

impl simplecss::Element for El<'_> {
    fn parent_element(&self) -> Option<Self> {
        let parent = self.dom.nodes[self.id].parent?;
        self.dom.element(parent).map(|_| El {
            dom: self.dom,
            id: parent,
        })
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        let parent = self.dom.nodes[self.id].parent?;
        let siblings = &self.dom.nodes[parent].children;
        let at = siblings.iter().position(|&c| c == self.id)?;
        siblings[..at]
            .iter()
            .rev()
            .find(|&&c| matches!(self.dom.nodes[c].data, Data::Element(_)))
            .map(|&id| El { dom: self.dom, id })
    }

    fn has_local_name(&self, name: &str) -> bool {
        self.dom
            .element(self.id)
            .is_some_and(|e| e.local().eq_ignore_ascii_case(name))
    }

    fn attribute_matches(&self, name: &str, operator: AttributeOperator<'_>) -> bool {
        let Some(element) = self.dom.element(self.id) else {
            return false;
        };
        match element.attr(name) {
            Some(value) if name == "class" => match operator {
                AttributeOperator::Contains(class) => {
                    value.split_ascii_whitespace().any(|c| c == class)
                }
                operator => operator.matches(value),
            },
            Some(value) => operator.matches(value),
            None => false,
        }
    }

    fn pseudo_class_matches(&self, class: PseudoClass<'_>) -> bool {
        match class {
            PseudoClass::FirstChild => self.prev_sibling_element().is_none(),
            PseudoClass::Lang(lang) => {
                let mut at = Some(self.id);
                while let Some(id) = at {
                    if let Some(value) = self.dom.element(id).and_then(|e| e.attr("lang")) {
                        let value = value.to_ascii_lowercase();
                        let lang = lang.to_ascii_lowercase();
                        return value == lang || value.starts_with(&format!("{lang}-"));
                    }
                    at = self.dom.nodes[id].parent;
                }
                false
            }
            PseudoClass::Link => self
                .dom
                .element(self.id)
                .is_some_and(|e| e.local() == "a" && e.attr("href").is_some()),
            _ => false,
        }
    }
}
