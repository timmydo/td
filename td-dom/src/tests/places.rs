use super::*;
use td_css::selectors::{MatchBudget, SelectorList};

/// An element whose place is not known, so that td-css walks to it.
#[derive(Clone, Copy)]
struct Walked<'t, 'd>(ElementRef<'t, 'd>);
impl Element for Walked<'_, '_> {
    fn tag_name(&self) -> &str {
        self.0.tag_name()
    }
    fn attribute(&self, name: &str) -> Option<&str> {
        self.0.attribute(name)
    }
    fn parent(&self) -> Option<Self> {
        self.0.parent().map(Self)
    }
    fn previous_sibling(&self) -> Option<Self> {
        self.0.previous_sibling().map(Self)
    }
    fn next_sibling(&self) -> Option<Self> {
        self.0.next_sibling().map(Self)
    }
    fn first_child(&self) -> Option<Self> {
        self.0.first_child().map(Self)
    }
    fn has_text(&self) -> bool {
        self.0.has_text()
    }
    fn is_link(&self) -> bool {
        self.0.is_link()
    }
}

const STRUCTURAL: &[&str] = &[
    ":first-child",
    ":last-child",
    ":only-child",
    ":first-of-type",
    ":last-of-type",
    ":only-of-type",
    ":nth-child(odd)",
    ":nth-child(-n+3)",
    ":nth-child(n+4)",
    ":nth-child(0)",
    ":nth-last-child(3n+1)",
    ":nth-last-child(-2n+5)",
    ":nth-of-type(2n)",
    ":nth-of-type(3)",
    ":nth-last-of-type(odd)",
    ":nth-last-of-type(-n+2)",
];

fn selector(text: &str) -> SelectorList {
    SelectorList::parse(text).unwrap()
}

#[test]
fn a_known_place_is_the_one_a_walk_finds() {
    // Six types among many children, past sixteen of them, alone, and at
    // the top of a fragment.
    let mut seed = 7u32;
    let mut children = |types: u32, count: u32| -> String {
        (0..count)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                format!("<x-{0}>t<!--c--></x-{0}> ", (seed >> 16) % types)
            })
            .collect()
    };
    let html = format!(
        "<div>{}</div><p>{}</p><b><i></i></b>{}<svg><g/></svg>",
        children(6, 60),
        children(24, 90),
        children(3, 7)
    );
    let mut live = MutableDocument::new(
        td_html::document::parse(&html).unwrap(),
        td_html::html5::ParseLimits::default(),
    )
    .unwrap();
    let mut fuel = Fuel::new(usize::MAX);
    let context = live
        .create_element("body", Namespace::Html, &mut fuel)
        .unwrap();
    let options = td_html::document::ParseOptions { scripting: true };
    let fragment = live
        .parse_fragment(context, &children(20, 40), options, &mut fuel)
        .unwrap();
    let mut index = indexed(&mut live);
    for receiver in [live.root(), fragment] {
        let tree = query(&mut index, &live, receiver).unwrap();
        assert!(tree.len() >= 40);
        for text in STRUCTURAL {
            let list = selector(text);
            for element in tree.elements() {
                assert_eq!(
                    list.test(&element, &mut MatchBudget::default()),
                    list.test(&Walked(element), &mut MatchBudget::default()),
                    "{text} {}",
                    element.tag_name()
                );
            }
        }
    }
}

#[test]
fn a_structural_test_costs_the_same_among_any_number_of_siblings() {
    let steps = |count: usize| -> (usize, usize) {
        let html = format!("<ul>{}</ul>", "<li></li>".repeat(count));
        let doc = td_html::document::parse(&html).unwrap();
        let tree = HtmlTree::new(&doc).unwrap();
        let mut known = 0;
        let mut walked = 0;
        for text in STRUCTURAL {
            let list = selector(text);
            for element in tree.elements().filter(|e| e.tag_name() == "li") {
                let mut budget = MatchBudget::default();
                list.test(&element, &mut budget).unwrap();
                known += budget.used();
                let mut budget = MatchBudget::default();
                list.test(&Walked(element), &mut budget).unwrap();
                walked += budget.used();
            }
        }
        (known, walked)
    };
    let (few, few_walked) = steps(100);
    let (many, many_walked) = steps(1000);
    println!("{few} steps known, {few_walked} walked; {many} known, {many_walked} walked");
    // The compound, its test and the place, an element and selector.
    assert_eq!(many - few, 900 * 3 * STRUCTURAL.len());
    assert!(many_walked > many * 50, "{many_walked}");
}
