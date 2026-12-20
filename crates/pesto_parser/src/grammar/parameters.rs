use crate::grammar::*;
use crate::syntax_kind::SyntaxKindSet;

pub(crate) const PARAMETER_START: SyntaxKindSet = SyntaxKindSet::new(&[T![ident], T![*], T![**]]);

/// Grammar: `Parameters = Parameter {',' Parameter}.`
pub(crate) fn parameters(p: &mut Parser, allow_type_annotations: bool) {
    // let m = p.start();
    parameter(p, allow_type_annotations);
    while p.at(T![,]) && PARAMETER_START.contains(p.nth(1)) {
        p.bump(T![,]);
        parameter(p, allow_type_annotations);
    }
    // m.complete(p, PARAMETERS);
    p.eat(T![,]);
}

/// Grammar: `Parameter  = identifier | identifier '=' Test | '*' | '*' identifier | '**' identifier`
pub(crate) fn parameter(p: &mut Parser, allow_type_annotations: bool) {
    let m = p.start();
    match p.current() {
        T![*] => {
            p.bump(T![*]);
            if name(p).is_some() && allow_type_annotations && p.eat(T![:]) {
                type_comments::union_type(p);
            }
            m.complete(p, ARGS_LIST_PARAMETER);
        }
        T![**] => {
            p.bump(T![**]);
            if name(p).is_none() {
                p.error("Expected identifier")
            } else if allow_type_annotations && p.eat(T![:]) {
                type_comments::union_type(p);
            }
            m.complete(p, KWARGS_DICT_PARAMETER);
        }
        T![ident] => {
            assert!(name(p).is_some());
            if allow_type_annotations && p.eat(T![:]) {
                type_comments::union_type(p);
            }
            if p.eat(T![=]) {
                if p.at_kinds(EXPR_START) {
                    test(p);
                } else {
                    p.error("Expected expression")
                }
            }
            m.complete(p, SIMPLE_PARAMETER);
        }
        _ => unreachable!(),
    }
}
