use std::sync::Arc;

use super::Attribute;
use super::AttributeKind;
use super::Macro;
use super::Rule;
use super::RuleAttributes;
use super::RuleKind;
use super::Struct;
use super::Tuple;
use super::Ty;
use super::TyKind;
use super::TypeRef;
use super::resolve_builtin_type_ref;
use crate::Name;
use crate::test_database::TestDatabaseBuilder;

#[test]
fn rule_parameters_and_context_fields_preserve_distinct_views_of_labels() {
    let db = TestDatabaseBuilder::default().build();
    let attrs = Arc::new(RuleAttributes {
        attrs: vec![
            (Name::from_str("removed"), None),
            (
                Name::from_str("input"),
                Some(Attribute::new(AttributeKind::Label, None, true, None, None)),
            ),
        ],
        expr: None,
    });
    for (kind, projected) in [
        (RuleKind::Build, Ty::target()),
        (RuleKind::Repository, Ty::label(&db)),
    ] {
        let rule = TyKind::Rule(Rule {
            kind: kind.clone(),
            doc: None,
            attrs: Some(Arc::clone(&attrs)),
        })
        .intern();
        let mut params = rule.params(&db).unwrap();
        let (first, _) = params.next().unwrap();
        assert!(first.is_common_rule_attr());
        assert_eq!(first.name(&db).unwrap().as_str(), "name");
        let (input, ty) = params.next().unwrap();
        assert_eq!(input.name(&db).unwrap().as_str(), "input");
        assert!(input.is_mandatory(&db));
        assert_eq!(ty, Ty::label(&db));
        assert!(params.last().unwrap().0.is_kwargs_dict(&db));
        let context = TyKind::Struct(Some(Struct::RuleAttributes {
            rule_kind: kind,
            attrs: Arc::clone(&attrs),
        }))
        .intern();
        let mut fields = context.fields(&db).unwrap();
        let (field, ty) = fields.next().unwrap();
        assert_eq!(field.name(&db).as_str(), "input");
        assert_eq!(ty, projected);
        assert!(fields.all(|(f, _)| !matches!(f.name(&db).as_str(), "input" | "removed")));
    }
    let symbolic = TyKind::Macro(Macro {
        attrs: Some(attrs),
        disallowed: Box::new([]),
        doc: None,
    })
    .intern();
    let mut params = symbolic.params(&db).unwrap();
    let (param, ty) = params.next().unwrap();
    assert_eq!(param.name(&db).unwrap().as_str(), "input");
    assert_eq!(ty, Ty::label(&db));
    assert!(params.next().is_none());
}

#[test]
fn nested_type_arguments_report_errors_without_losing_valid_siblings() {
    let db = TestDatabaseBuilder::default().build();
    let reference = |name, args: Vec<TypeRef>| {
        TypeRef::Name(Name::from_str(name), Some(args.into_boxed_slice()))
    };
    let int = TypeRef::from_str_opt("int");
    let valid = reference("tuple", vec![int.clone(), TypeRef::Ellipsis]);
    let (ty, errors) = resolve_builtin_type_ref(&db, &valid);
    assert!(errors.is_empty());
    assert_eq!(ty, TyKind::Tuple(Tuple::Variable(Ty::int())).intern());

    let malformed = reference(
        "dict",
        vec![
            reference("list", vec![int, TypeRef::Ellipsis]),
            TypeRef::Ellipsis,
        ],
    );
    let (ty, errors) = resolve_builtin_type_ref(&db, &malformed);
    assert_eq!(ty, Ty::dict(Ty::list(Ty::int()), Ty::unknown(), None));
    assert_eq!(
        errors,
        [
            "Expected exactly one type argument",
            "\"...\" is not allowed in this context"
        ]
    );
}
