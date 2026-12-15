use std::{
    any::{Any, TypeId},
    mem,
    rc::Rc,
};

use gpui_util::collections::TypeIdHashMap;

use crate::{
    AnyElement, App, Bounds, Element, ElementId, Global, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Window,
};

#[derive(Clone, Default)]
pub struct RenderScope(Option<Rc<TypeIdHashMap<Rc<dyn Any>>>>);

impl RenderScope {
    pub(crate) fn same_globals(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(left), Some(right)) => Rc::ptr_eq(left, right),
            _ => false,
        }
    }

    pub fn with_global<G: Global>(mut self, value: G) -> Self {
        Rc::make_mut(self.0.get_or_insert_with(Rc::default))
            .insert(TypeId::of::<G>(), Rc::new(value));
        self
    }

    pub fn wrap(&self, child: impl IntoElement) -> AnyElement {
        let child = child.into_any_element();
        if self.0.is_none() {
            return child;
        }
        ScopedElement {
            scope: self.clone(),
            child,
        }
        .into_any_element()
    }

    pub(crate) fn get<G: Global>(&self) -> Option<&G> {
        self.0.as_ref()?.get(&TypeId::of::<G>())?.downcast_ref()
    }

    pub(crate) fn enter<R>(
        self,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> R {
        let previous = mem::replace(&mut window.render_scope, self.clone());
        let previous_app = mem::replace(&mut cx.render_scope, self);
        let result = f(window, cx);
        cx.render_scope = previous_app;
        window.render_scope = previous;
        result
    }
}

struct ScopedElement {
    scope: RenderScope,
    child: AnyElement,
}

impl Element for ScopedElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let layout = self.scope.clone().enter(window, cx, |window, cx| {
            self.child.request_layout(window, cx)
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.scope.clone().enter(window, cx, |window, cx| {
            self.child.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.scope
            .clone()
            .enter(window, cx, |window, cx| self.child.paint(window, cx));
    }
}
