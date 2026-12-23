//! A deliberately narrow proof for retaining a value across a new lowering.
//! Structural equality includes the literal value, never a source position.

use std::sync::Arc;

use pesto_bazel::APIContext;
use pesto_common::File;
use pesto_syntax::ast::AssignOp;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::FileInference;
use super::bodies::Bodies;
use super::bodies::Body;
use super::bodies::collect_callers;
use super::constants;
use super::constants::Constant;
use crate::Db;
use crate::Name;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Function;
use crate::def::LoadItem;
use crate::def::Module;
use crate::def::Stmt;
use crate::module;
use crate::typeck::Ty;

// Only direct, unique scalar assignments can transfer assignment markers.
struct Binding {
    lhs: ExprId,
    rhs: ExprId,
}

#[derive(PartialEq, Eq)]
pub(super) struct Alias {
    pub(super) source: Name,
    pub(super) target: Name,
}

#[derive(PartialEq, Eq)]
struct Load {
    path: Box<str>,
    // Local name, remote symbol. Keep the order and empty load statements.
    items: Vec<(Name, Name)>,
}

pub(super) fn import_names(item: &LoadItem) -> (Name, Name) {
    match item {
        LoadItem::Direct { name, .. } => (Name::from_str(name), Name::from_str(name)),
        LoadItem::Aliased { alias, name, .. } => (alias.clone(), Name::from_str(name)),
    }
}

#[derive(Default)]
pub(super) struct Bindings {
    values: FxHashMap<Name, Vec<Constant>>,
    direct: FxHashMap<Name, Binding>,
    aliases: FxHashMap<Name, Alias>,
    bodies: Bodies,
    imports: FxHashSet<Name>,
    loads: Vec<Load>,
    eligible: bool,
}

impl Bindings {
    pub(super) fn collect(db: &dyn Db, file: File) -> Self {
        let m = module(db, file);
        let eligible = file.api_context(db) == APIContext::Bzl;
        if !eligible && !m.top_level.iter().any(|id| {
            matches!(m[*id], Stmt::Assign { rhs, .. } if matches!(m[rhs], Expr::Literal { .. }))
        }) {
            return Self::default();
        }
        let mut result = Self {
            eligible,
            ..Self::default()
        };
        let mut counts = FxHashMap::<Name, usize>::default();
        for &stmt in &m.top_level {
            match &m[stmt] {
                Stmt::Assign {
                    lhs,
                    rhs,
                    op,
                    type_ref,
                } => {
                    let Some(names) = constants::targets(m, *lhs) else {
                        return Self::default();
                    };
                    for name in names {
                        *counts.entry(name).or_default() += 1;
                    }
                    if matches!(op, Some(AssignOp::Normal)) && type_ref.is_none() {
                        result.assignment(m, *lhs, *rhs);
                    }
                }
                Stmt::Def { func, stmts } => {
                    let name = func.name(db);
                    *counts.entry(name.clone()).or_default() += 1;
                    if result.eligible
                        && !name.is_missing()
                        && let Some(body) = Body::collect(db, m, *func, stmts)
                    {
                        result.bodies.insert(name, body);
                    }
                }
                Stmt::Load { load_stmt, items } => {
                    let mut load = Load {
                        path: load_stmt.module(db).clone(),
                        items: Vec::new(),
                    };
                    for &item in items {
                        let (local, remote) = import_names(&m[item]);
                        *counts.entry(local.clone()).or_default() += 1;
                        result.imports.insert(local.clone());
                        load.items.push((local, remote));
                    }
                    result.loads.push(load);
                }
                Stmt::Pass | Stmt::Expr { .. } => {}
                _ => return Self::default(),
            }
        }
        // A nested load can introduce a cycle. Ordered load topology must
        // still be compared even if a particular alias cannot be reused.
        if result
            .loads
            .iter()
            .map(|load| load.items.len())
            .sum::<usize>()
            != m.load_items.len()
        {
            return Self::default();
        }
        let unique = |name: &Name| counts.get(name) == Some(&1);
        result.imports.retain(unique);
        result.bodies.retain(|name, _| unique(name));
        result.direct.retain(|name, _| unique(name));
        result
            .aliases
            .retain(|name, alias| unique(name) && unique(&alias.source) && unique(&alias.target));
        // Every assignment to the name must have been accounted for, even
        // if the last visible assignment happens to be identical.
        result
            .values
            .retain(|name, history| history.len() == counts[name]);
        for body in result.bodies.values_mut() {
            body.resolve_intrinsics(&counts);
        }
        collect_callers(db, file, m, &result.aliases, &mut result.bodies);
        result
    }

    fn assignment(&mut self, m: &Module, lhs: ExprId, rhs: ExprId) {
        if let Some(items) = constants::assignments(m, lhs, rhs) {
            // A repeated name in one pattern is a single scope. It cannot
            // be compared as two successive assignment statements.
            if items.len() > 1 {
                let mut seen = FxHashSet::default();
                if items.iter().any(|(name, _)| !seen.insert(name)) {
                    return;
                }
            }
            for (name, value) in items {
                if matches!(m[lhs], Expr::Name { .. })
                    && matches!(m[rhs], Expr::Literal { .. })
                    && value.scalar().is_some()
                {
                    self.direct.insert(name.clone(), Binding { lhs, rhs });
                }
                self.values.entry(name).or_default().push(value);
            }
        } else if let (Expr::Name { name }, Expr::Name { name: source }) = (&m[lhs], &m[rhs]) {
            // Alias resolution happens at assignment time. Never follow a
            // forward reference or a cycle through the final module scope.
            let target = if self.bodies.contains_key(source) {
                source.clone()
            } else if let Some(prev) = self.aliases.get(source) {
                prev.target.clone()
            } else {
                return;
            };
            self.aliases.insert(
                name.clone(),
                Alias {
                    source: source.clone(),
                    target,
                },
            );
        }
    }

    pub(super) fn is_alias(&self, name: &Name) -> bool {
        self.aliases.contains_key(name)
    }

    pub(super) fn reexports(&self, name: &Name) -> bool {
        self.eligible && self.imports.contains(name)
    }

    pub(super) fn matches_function(&self, name: &Name, func: Function) -> bool {
        let target = self.aliases.get(name).map_or(name, |alias| &alias.target);
        self.reexports(name)
            || self
                .bodies
                .get(target)
                .is_some_and(|body| body.function() == func)
    }

    pub(super) fn matches(&self, name: &Name, ty: &Ty) -> bool {
        self.reexports(name)
            || self.eligible
                && self
                    .values
                    .get(name)
                    .is_some_and(|values| values.last().is_some_and(|last| last.matches(ty)))
    }

    pub(super) fn has_candidates(&self) -> bool {
        !self.imports.is_empty() || self.can_keep_siblings()
    }

    // One import alone cannot survive losing that import.
    pub(super) fn can_keep_siblings(&self) -> bool {
        !self.values.is_empty() || !self.bodies.is_empty() || self.imports.len() > 1
    }
}

pub(super) struct BindingChange {
    pub(super) before: Arc<Bindings>,
    pub(super) after: Arc<Bindings>,
    stable: FxHashSet<Name>,
    dependents: FxHashMap<Name, Vec<Name>>,
}

impl BindingChange {
    pub(super) fn new(before: Arc<Bindings>, after: Arc<Bindings>) -> Option<Self> {
        if before.loads != after.loads || before.eligible != after.eligible {
            return None;
        }
        let mut stable: FxHashSet<_> = after
            .imports
            .intersection(&before.imports)
            .cloned()
            .collect();
        let mut dependents = FxHashMap::<Name, Vec<Name>>::default();
        for (name, value) in &after.values {
            if before.values.get(name).is_some_and(|old| old == value) {
                stable.insert(name.clone());
            }
        }
        for (name, alias) in &after.aliases {
            if before.aliases.get(name) == Some(alias) {
                stable.insert(name.clone());
                dependents
                    .entry(alias.source.clone())
                    .or_default()
                    .push(name.clone());
            }
        }
        for (name, body) in &after.bodies {
            if !before
                .bodies
                .get(name)
                .is_some_and(|old| old.same_definition(body))
            {
                continue;
            }
            let inputs = body.dependencies();
            stable.insert(name.clone());
            for input in inputs {
                dependents.entry(input).or_default().push(name.clone());
            }
        }
        // Start with all matching definitions, then remove each broken edge's
        // dependents. This keeps closed recursive components together without
        // recursing on the Rust stack.
        let broken = dependents
            .iter()
            .filter(|(name, _)| !stable.contains(*name))
            .flat_map(|(_, users)| users.iter().cloned())
            .collect();
        let mut result = Self {
            before,
            after,
            stable,
            dependents,
        };
        result.revoke(broken);
        Some(result)
    }

    pub(super) fn stable_functions(&self) -> impl Iterator<Item = Function> + '_ {
        self.after
            .bodies
            .iter()
            .filter(|(name, _)| self.stable.contains(*name))
            .flat_map(|(_, body)| body.handles())
    }

    pub(super) fn unchanged(&self, name: &Name) -> bool {
        self.after.eligible && self.stable.contains(name)
    }

    pub(super) fn revoke_opaque_calls(&mut self, sites: &FxHashSet<ExprId>) {
        // IDs here belong exclusively to the previous lowering.
        let blocked = self
            .before
            .bodies
            .iter()
            .filter(|(_, body)| body.indirect.iter().any(|id| sites.contains(id)))
            .map(|(name, _)| name.clone())
            .collect();
        self.revoke(blocked);
    }

    pub(super) fn retains_dependencies(&self) -> bool {
        self.stable
            .iter()
            .any(|name| !self.after.values.contains_key(name))
    }

    pub(super) fn revoke(&mut self, mut pending: Vec<Name>) -> bool {
        let mut changed = false;
        while let Some(name) = pending.pop() {
            if self.stable.remove(&name) {
                changed = true;
                if let Some(users) = self.dependents.remove(&name) {
                    pending.extend(users);
                }
            }
        }
        changed
    }

    pub(super) fn affected_imports(
        &self,
        mut affected: impl FnMut(&str, &Name) -> bool,
    ) -> Vec<Name> {
        let mut result = Vec::new();
        for load in &self.after.loads {
            for (local, remote) in &load.items {
                if affected(&load.path, remote) {
                    result.push(local.clone());
                }
            }
        }
        result
    }

    pub(super) fn reuse(&self, old: &FileInference, new: &mut FileInference) {
        // Never carry an arena ID across lowerings. Even the same index
        // belongs to a different arena. Rebuild uses, flow and diagnostics.
        for (name, body) in &self.after.bodies {
            if self.stable.contains(name) {
                self.before.bodies[name].reuse(body, old, new);
            }
        }
        for (name, next) in &self.after.direct {
            if name.as_str().starts_with('_') || !self.stable.contains(name) {
                continue;
            }
            let Some(prev) = self.before.direct.get(name) else {
                continue;
            };
            let value = &self.after.values[name][0];
            if let Some(lhs) = old.type_of_expr.get(&prev.lhs)
                && let Some(rhs) = old.type_of_expr.get(&prev.rhs)
                && value.matches(lhs)
                && value.matches(rhs)
            {
                new.type_of_expr.insert(next.lhs, lhs.clone());
                new.type_of_expr.insert(next.rhs, rhs.clone());
                if old.source_assign_done.contains(&prev.rhs) {
                    new.source_assign_done.insert(next.rhs);
                }
            }
        }
    }
}
