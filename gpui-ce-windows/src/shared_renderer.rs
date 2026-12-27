use std::{
    cell::{Ref, RefCell, RefMut},
    ops::{Deref, DerefMut},
    sync::Arc,
};

use gpui::WindowsVideoPresenter;
use parking_lot::{ReentrantMutex, ReentrantMutexGuard};

use crate::DirectXRenderer;

static DRAWING: ReentrantMutex<()> = ReentrantMutex::new(());

struct Shared(RefCell<Option<DirectXRenderer>>);

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub(crate) struct SharedRenderer {
    shared: Arc<Shared>,
    presenters: Arc<()>,
}

pub(crate) struct RendererRef<'a> {
    renderer: Ref<'a, DirectXRenderer>,
    _drawing: ReentrantMutexGuard<'static, ()>,
}

pub(crate) struct RendererRefMut<'a> {
    renderer: RefMut<'a, DirectXRenderer>,
    _drawing: ReentrantMutexGuard<'static, ()>,
}

impl SharedRenderer {
    pub(crate) fn new(renderer: DirectXRenderer) -> Self {
        Self {
            shared: Arc::new(Shared(RefCell::new(Some(renderer)))),
            presenters: Arc::new(()),
        }
    }

    pub(crate) fn borrow(&self) -> RendererRef<'_> {
        let drawing = DRAWING.lock();
        RendererRef {
            renderer: Ref::map(self.shared.0.borrow(), |renderer| {
                renderer.as_ref().expect("the window is open")
            }),
            _drawing: drawing,
        }
    }

    pub(crate) fn borrow_mut(&self) -> RendererRefMut<'_> {
        let drawing = DRAWING.lock();
        RendererRefMut {
            renderer: RefMut::map(self.shared.0.borrow_mut(), |renderer| {
                renderer.as_mut().expect("the window is open")
            }),
            _drawing: drawing,
        }
    }

    pub(crate) fn has_presenters(&self) -> bool {
        Arc::strong_count(&self.presenters) > 1
    }

    pub(crate) fn video_presenter(&self) -> WindowsVideoPresenter {
        let shared = Arc::downgrade(&self.shared);
        let presenter = self.presenters.clone();
        WindowsVideoPresenter::new(move || {
            let _presenter = &presenter;
            shared
                .upgrade()
                .is_some_and(|shared| shared.present_video())
        })
    }
}

impl Shared {
    fn present_video(&self) -> bool {
        let _drawing = DRAWING.lock();
        self.0
            .try_borrow_mut()
            .is_ok_and(|mut renderer| renderer.as_mut().is_some_and(|r| r.present_video()))
    }
}

impl Drop for SharedRenderer {
    fn drop(&mut self) {
        let _drawing = DRAWING.lock();
        drop(self.shared.0.take());
    }
}

impl Deref for RendererRef<'_> {
    type Target = DirectXRenderer;

    fn deref(&self) -> &Self::Target {
        &self.renderer
    }
}

impl Deref for RendererRefMut<'_> {
    type Target = DirectXRenderer;

    fn deref(&self) -> &Self::Target {
        &self.renderer
    }
}

impl DerefMut for RendererRefMut<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.renderer
    }
}
