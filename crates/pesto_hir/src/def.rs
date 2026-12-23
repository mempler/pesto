use std::collections::HashSet;
use std::fmt;
use std::ops::Index;

use either::Either;
use id_arena::Arena;
use id_arena::Id;
use pesto_common::File;
use pesto_common::InFile;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::AstPtr;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::SyntaxNodePtr;
use pesto_syntax::ast::UnaryOp;
use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::Db;
use crate::typeck::TypeRef;

pub(crate) mod codeflow;
mod lower;
pub(crate) mod resolver;
pub(crate) mod scope;

#[cfg(test)]
mod tests;

pub(crate) type ModulePtr = AstPtr<ast::Module>;

pub(crate) type ExprId = Id<Expr>;
pub(crate) type ExprPtr = AstPtr<ast::Expression>;

pub(crate) type StmtId = Id<Stmt>;
pub(crate) type StmtPtr = AstPtr<ast::Statement>;

pub(crate) type ParamId = Id<Param>;
pub(crate) type ParamPtr = AstPtr<ast::Parameter>;

pub(crate) type LoadItemId = Id<LoadItem>;
pub(crate) type LoadItemPtr = AstPtr<ast::LoadItem>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Module {
    pub(crate) exprs: Arena<Expr>,
    pub(crate) stmts: Arena<Stmt>,
    pub(crate) params: Arena<Param>,
    functions: Vec<FunctionMetadata>,
    pub(crate) load_items: Arena<LoadItem>,
    pub(crate) top_level: Box<[StmtId]>,
    pub(crate) type_ignore_comment_lines: HashSet<u32>,
    pub(crate) call_expr_with_impl_fn: FxHashMap<Name, ExprId>,
    pub(crate) param_to_def_stmt: FxHashMap<ParamId, (StmtId, usize)>,
    pub(crate) param_to_lambda_expr: FxHashMap<ParamId, ExprId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModuleSourceMap {
    pub root: ModulePtr,
    pub expr_map: FxHashMap<ExprPtr, ExprId>,
    pub expr_map_back: FxHashMap<ExprId, ExprPtr>,
    pub stmt_map: FxHashMap<StmtPtr, StmtId>,
    pub stmt_map_back: FxHashMap<StmtId, StmtPtr>,
    pub param_map: FxHashMap<ParamPtr, ParamId>,
    pub param_map_back: FxHashMap<ParamId, ParamPtr>,
    pub load_item_map: FxHashMap<LoadItemPtr, LoadItemId>,
    pub load_item_map_back: FxHashMap<LoadItemId, LoadItemPtr>,
}

impl Module {
    pub(crate) fn new_with_source_map(
        db: &dyn Db,
        file: File,
        syntax: ast::Module,
    ) -> (Self, ModuleSourceMap) {
        lower::lower_module(db, file, syntax)
    }
}

impl Index<ExprId> for Module {
    type Output = Expr;

    fn index(&self, index: ExprId) -> &Self::Output {
        &self.exprs[index]
    }
}

impl Index<StmtId> for Module {
    type Output = Stmt;

    fn index(&self, index: StmtId) -> &Self::Output {
        &self.stmts[index]
    }
}

impl Index<ParamId> for Module {
    type Output = Param;

    fn index(&self, index: ParamId) -> &Self::Output {
        &self.params[index]
    }
}

impl Index<LoadItemId> for Module {
    type Output = LoadItem;

    fn index(&self, index: LoadItemId) -> &Self::Output {
        &self.load_items[index]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Expr {
    Missing,
    Name {
        name: Name,
    },
    Literal {
        literal: Literal,
    },
    If {
        if_expr: ExprId,
        test: ExprId,
        else_expr: ExprId,
    },
    Unary {
        op: Option<UnaryOp>,
        expr: ExprId,
    },
    Binary {
        lhs: ExprId,
        rhs: ExprId,
        op: Option<BinaryOp>,
    },
    Lambda {
        func: Function,
        body: ExprId,
    },
    List {
        exprs: Box<[ExprId]>,
    },
    ListComp {
        expr: ExprId,
        comp_clauses: Box<[CompClause]>,
    },
    Dict {
        entries: Box<[DictEntry]>,
    },
    DictComp {
        entry: DictEntry,
        comp_clauses: Box<[CompClause]>,
    },
    Tuple {
        exprs: Box<[ExprId]>,
    },
    Paren {
        expr: ExprId,
    },
    Dot {
        expr: ExprId,
        field: Name,
    },
    Call {
        callee: ExprId,
        args: Box<[Argument]>,
    },
    Index {
        lhs: ExprId,
        index: ExprId,
    },
    Slice {
        lhs: ExprId,
        start: Option<ExprId>,
        end: Option<ExprId>,
        step: Option<ExprId>,
    },
}

impl Expr {
    pub(crate) fn walk_child_exprs(&self, mut f: impl FnMut(ExprId)) {
        match self {
            Self::If {
                if_expr,
                test,
                else_expr,
            } => {
                f(*if_expr);
                f(*test);
                f(*else_expr);
            }
            Self::Unary { expr, .. } => f(*expr),
            Self::Binary { lhs, rhs, .. } => {
                f(*lhs);
                f(*rhs);
            }
            Self::Lambda { body, .. } => f(*body),
            Self::List { exprs } => exprs.iter().copied().for_each(f),
            Self::ListComp { expr, comp_clauses } => {
                Self::walk_comp_clause_expressions(comp_clauses, &mut f);
                f(*expr);
            }
            Self::Dict { entries } => {
                for entry in entries {
                    f(entry.key);
                    f(entry.value);
                }
            }
            Self::DictComp {
                entry,
                comp_clauses,
            } => {
                Self::walk_comp_clause_expressions(comp_clauses, &mut f);
                f(entry.key);
                f(entry.value);
            }
            Self::Tuple { exprs } => exprs.iter().copied().for_each(f),
            Self::Paren { expr } => f(*expr),
            Self::Dot { expr, .. } => f(*expr),
            Self::Call { callee, args } => {
                f(*callee);
                for arg in args {
                    match arg {
                        Argument::Simple { expr }
                        | Argument::Keyword { expr, .. }
                        | Argument::UnpackedList { expr }
                        | Argument::UnpackedDict { expr } => f(*expr),
                    }
                }
            }
            Self::Index { lhs, index } => {
                f(*lhs);
                f(*index);
            }
            Self::Slice {
                lhs,
                start,
                end,
                step,
            } => {
                f(*lhs);
                start.map(&mut f);
                end.map(&mut f);
                step.map(&mut f);
            }
            _ => {}
        }
    }

    fn walk_comp_clause_expressions(comp_clauses: &[CompClause], mut f: impl FnMut(ExprId)) {
        for comp_clause in comp_clauses {
            match comp_clause {
                CompClause::For { iterable, targets } => {
                    f(*iterable);
                    targets.iter().copied().for_each(&mut f);
                }
                CompClause::If { test } => f(*test),
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stmt {
    Def {
        func: Function,
        stmts: Box<[StmtId]>,
    },
    If {
        test: ExprId,
        if_stmts: Box<[StmtId]>,
        elif_or_else_stmts: Option<Either<StmtId, Box<[StmtId]>>>,
    },
    For {
        iterable: ExprId,
        targets: Box<[ExprId]>,
        stmts: Box<[StmtId]>,
    },
    Return {
        expr: Option<ExprId>,
    },
    Break,
    Continue,
    Pass,
    Assign {
        lhs: ExprId,
        rhs: ExprId,
        op: Option<AssignOp>,
        type_ref: Option<(TypeRef, TextRange)>,
    },
    Load {
        load_stmt: LoadStmt,
        items: Box<[LoadItemId]>,
    },
    Expr {
        expr: ExprId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Argument {
    Simple { expr: ExprId },
    Keyword { name: Name, expr: ExprId },
    UnpackedList { expr: ExprId },
    UnpackedDict { expr: ExprId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Param {
    Simple {
        name: Name,
        default: Option<ExprId>,
        type_ref: Option<TypeRef>,
        doc_type_ref: Option<TypeRef>,
        doc: Option<Box<str>>,
    },
    ArgsList {
        name: Name,
        type_ref: Option<TypeRef>,
        doc_type_ref: Option<TypeRef>,
        doc: Option<Box<str>>,
    },
    KwargsDict {
        name: Name,
        type_ref: Option<TypeRef>,
        doc_type_ref: Option<TypeRef>,
        doc: Option<Box<str>>,
    },
}

impl Param {
    pub(crate) fn is_optional(&self) -> bool {
        matches!(
            self,
            &Self::Simple {
                default: Some(_),
                ..
            } | &Self::ArgsList { .. }
                | &Self::KwargsDict { .. }
        )
    }

    pub(crate) fn name(&self) -> &Name {
        match self {
            Self::Simple { name, .. }
            | Self::ArgsList { name, .. }
            | Self::KwargsDict { name, .. } => name,
        }
    }

    pub(crate) fn type_ref(&self) -> Option<TypeRef> {
        match self {
            Self::Simple { type_ref, .. }
            | Self::ArgsList { type_ref, .. }
            | Self::KwargsDict { type_ref, .. } => type_ref.clone(),
        }
    }

    pub(crate) fn doc(&self) -> Option<&str> {
        match self {
            Self::Simple { doc, .. }
            | Self::ArgsList { doc, .. }
            | Self::KwargsDict { doc, .. } => doc.as_deref(),
        }
    }
}

#[salsa::tracked]
pub struct LoadStmt {
    #[return_ref]
    pub(crate) module: Box<str>,
    pub(crate) ptr: SyntaxNodePtr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadItem {
    Direct {
        name: Box<str>,
        load_stmt: LoadStmt,
    },
    Aliased {
        alias: Name,
        name: Box<str>,
        load_stmt: LoadStmt,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompClause {
    For {
        iterable: ExprId,
        targets: Box<[ExprId]>,
    },
    If {
        test: ExprId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DictEntry {
    pub(crate) key: ExprId,
    pub(crate) value: ExprId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Literal {
    Int(u64),
    Float,
    String(InternedString),
    Bytes,
    Bool(bool),
    None,
}

impl Literal {
    fn from_ast_literal(db: &dyn Db, value: &ast::LiteralKind) -> Self {
        match value {
            ast::LiteralKind::Int(lit) => Self::Int(lit.value().unwrap_or(0)),
            ast::LiteralKind::Float(_) => Self::Float,
            ast::LiteralKind::String(lit) => {
                Self::String(InternedString::new(db, lit.value().unwrap_or_default()))
            }
            ast::LiteralKind::Bytes(_) => Self::Bytes,
            ast::LiteralKind::Bool(lit) => Self::Bool(*lit),
            ast::LiteralKind::None => Self::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Name(SmolStr);

impl Name {
    pub(crate) fn from_str(name: &str) -> Self {
        Self::new(SmolStr::new(name))
    }

    pub(crate) fn missing() -> Self {
        Self::new(SmolStr::new_inline("[missing name]"))
    }

    pub fn is_missing(&self) -> bool {
        &self.0 == "[missing name]"
    }

    pub fn from_ast_name(name: ast::Name) -> Self {
        Self::from_str(name.name().as_ref().map_or("", |name| name.text()))
    }

    pub fn from_ast_name_ref(name: ast::NameRef) -> Self {
        Self::from_str(name.name().as_ref().map_or("", |name| name.text()))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub(crate) fn new_inline(name: &'static str) -> Self {
        Self::new(SmolStr::new_inline(name))
    }

    fn new(repr: SmolStr) -> Self {
        Self(repr)
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[salsa::interned]
pub(crate) struct InternedString {
    #[return_ref]
    pub(crate) value: Box<str>,
}

/// A definition or lambda in a lowered module. A cached type can reach this
/// handle before its file has been visited in the current revision. Looking
/// up metadata through the owning module lets Salsa validate it on demand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Function {
    pub(crate) file: File,
    index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FunctionMetadata {
    // Statement IDs belong to one lowering. Resolve them here instead of
    // carrying an arena ID in a type that can survive an edit.
    stmt: Option<StmtId>,
    name: Name,
    ret_type_ref: Option<TypeRef>,
    doc: Option<Box<str>>,
    ptr: SyntaxNodePtr,
    params: Box<[ParamId]>,
}

impl Function {
    fn index(self) -> usize {
        self.index as usize
    }

    fn metadata(self, db: &dyn Db) -> &FunctionMetadata {
        &crate::module(db, self.file).functions[self.index()]
    }

    pub(crate) fn file(self, _db: &dyn Db) -> File {
        self.file
    }

    pub(crate) fn def_stmt(self, db: &dyn Db) -> InFile<StmtId> {
        InFile {
            file: self.file,
            value: self
                .metadata(db)
                .stmt
                .expect("named function has a statement"),
        }
    }

    pub(crate) fn name(self, db: &dyn Db) -> Name {
        self.metadata(db).name.clone()
    }

    pub(crate) fn ret_type_ref(self, db: &dyn Db) -> Option<TypeRef> {
        self.metadata(db).ret_type_ref.clone()
    }

    pub(crate) fn doc(self, db: &dyn Db) -> Option<&str> {
        self.metadata(db).doc.as_deref()
    }

    pub(crate) fn params(self, db: &dyn Db) -> &[ParamId] {
        &self.metadata(db).params
    }

    pub(crate) fn syntax_node_ptr(self, db: &dyn Db) -> InFile<SyntaxNodePtr> {
        InFile {
            file: self.file,
            value: self.metadata(db).ptr,
        }
    }
}
