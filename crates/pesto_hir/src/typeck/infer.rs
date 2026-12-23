//! Entry points and primitive types shared by the inference passes. All passes run inside a
//! single query session and use its revision-scoped memo tables.

use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TypecheckCancelled;
use crate::typeck::intrinsics::IntrinsicTypes;

mod assignments;
mod containers;
mod expressions;
mod flow;
mod functions;
mod kwargs;
mod loads;
mod operators;
mod parameters;
mod statements;

impl TyContext<'_> {
    pub(super) fn unwind_if_cancelled(&self) {
        if self.shared_state.cancelled.load() {
            TypecheckCancelled.throw();
        }
    }

    fn types(&self) -> &IntrinsicTypes {
        self.intrinsics.types(self.db)
    }

    fn any_ty(&self) -> Ty {
        self.types().any.clone()
    }

    fn unbound_ty(&self) -> Ty {
        self.types().unbound.clone()
    }

    fn unknown_ty(&self) -> Ty {
        self.types().unknown.clone()
    }

    fn none_ty(&self) -> Ty {
        self.types().none.clone()
    }

    fn bool_ty(&self) -> Ty {
        self.types().bool.clone()
    }

    fn int_ty(&self) -> Ty {
        self.types().int.clone()
    }

    fn float_ty(&self) -> Ty {
        self.types().float.clone()
    }

    fn string_ty(&self) -> Ty {
        self.types().string.clone()
    }

    fn bytes_ty(&self) -> Ty {
        self.types().bytes.clone()
    }
}
