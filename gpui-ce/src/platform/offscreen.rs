use crate::{
    App, Bounds, DevicePixels, DispatchEventResult, Modifiers, Pixels,
    PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow, Point,
    PromptButton, PromptLevel, RequestFrameOptions, Scene, Size, WindowAppearance,
    WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowHandle, WindowVisibility,
};
use anyhow::{Result, anyhow};
use raw_window_handle::{HandleError, HasDisplayHandle, HasWindowHandle};
use std::{cell::RefCell, rc::Rc, sync::Arc};

/// Draws the scenes of an [`OffscreenWindow`] into a texture the embedder owns.
pub trait OffscreenRenderer {
    /// Draws `scene` at `size`, in device pixels.
    fn draw(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()>;

    /// Returns the atlas the renderer keeps glyphs and images in.
    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas>;
}

/// The size and scale of a window opened with [`App::open_offscreen_window`].
#[derive(Clone, Copy, Debug)]
pub struct OffscreenWindowOptions {
    /// The size of the drawing target, in device pixels.
    pub size: Size<DevicePixels>,
    /// The number of device pixels per logical pixel.
    pub scale_factor: f32,
}

#[derive(Default)]
struct Callbacks {
    request_frame: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Option<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status_change: Option<Box<dyn FnMut(bool)>>,
    resize: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    should_close: Option<Box<dyn FnMut() -> bool>>,
    hit_test_window_control: Option<Box<dyn FnMut() -> Option<WindowControlArea>>>,
    close: Option<Box<dyn FnOnce()>>,
}

struct State {
    size: Size<DevicePixels>,
    scale_factor: f32,
    renderer: Box<dyn OffscreenRenderer>,
    sprite_atlas: Arc<dyn PlatformAtlas>,
    callbacks: Callbacks,
    input_handler: Option<PlatformInputHandler>,
    mouse_position: Point<Pixels>,
    modifiers: Modifiers,
    drew: bool,
    last_error: Option<anyhow::Error>,
}

impl State {
    fn logical_size(&self) -> Size<Pixels> {
        Size {
            width: Pixels(self.size.width.0 as f32 / self.scale_factor),
            height: Pixels(self.size.height.0 as f32 / self.scale_factor),
        }
    }
}

pub(crate) struct OffscreenPlatformWindow {
    state: Rc<RefCell<State>>,
}

impl HasWindowHandle for OffscreenPlatformWindow {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, HandleError> {
        Err(HandleError::Unavailable)
    }
}

impl HasDisplayHandle for OffscreenPlatformWindow {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, HandleError> {
        Err(HandleError::Unavailable)
    }
}

impl OffscreenPlatformWindow {
    pub(crate) fn new(
        options: OffscreenWindowOptions,
        renderer: Box<dyn OffscreenRenderer>,
    ) -> (Self, OffscreenControl) {
        let sprite_atlas = renderer.sprite_atlas();
        let state = Rc::new(RefCell::new(State {
            size: options.size,
            scale_factor: options.scale_factor.max(0.01),
            renderer,
            sprite_atlas,
            callbacks: Callbacks::default(),
            input_handler: None,
            mouse_position: Point::default(),
            modifiers: Modifiers::default(),
            drew: false,
            last_error: None,
        }));
        (
            Self {
                state: state.clone(),
            },
            OffscreenControl { state },
        )
    }
}

#[derive(Clone)]
pub(crate) struct OffscreenControl {
    state: Rc<RefCell<State>>,
}

impl OffscreenControl {
    pub(crate) fn take_drew(&self) -> bool {
        std::mem::take(&mut self.state.borrow_mut().drew)
    }

    pub(crate) fn take_error(&self) -> Option<anyhow::Error> {
        self.state.borrow_mut().last_error.take()
    }

    pub(crate) fn resize(&self, size: Size<DevicePixels>, scale_factor: f32) {
        let (logical, scale, callback) = {
            let mut state = self.state.borrow_mut();
            state.size = size;
            state.scale_factor = scale_factor.max(0.01);
            (
                state.logical_size(),
                state.scale_factor,
                state.callbacks.resize.take(),
            )
        };
        if let Some(mut callback) = callback {
            callback(logical, scale);
            let mut state = self.state.borrow_mut();
            if state.callbacks.resize.is_none() {
                state.callbacks.resize = Some(callback);
            }
        }
    }

    pub(crate) fn dispatch(&self, event: PlatformInput) -> DispatchEventResult {
        {
            let mut state = self.state.borrow_mut();
            match &event {
                PlatformInput::MouseMove(event) => {
                    state.mouse_position = event.position;
                    state.modifiers = event.modifiers;
                }
                PlatformInput::MouseDown(event) => {
                    state.mouse_position = event.position;
                    state.modifiers = event.modifiers;
                }
                PlatformInput::MouseUp(event) => {
                    state.mouse_position = event.position;
                    state.modifiers = event.modifiers;
                }
                PlatformInput::ScrollWheel(event) => {
                    state.mouse_position = event.position;
                    state.modifiers = event.modifiers;
                }
                PlatformInput::KeyDown(event) => state.modifiers = event.keystroke.modifiers,
                PlatformInput::KeyUp(event) => state.modifiers = event.keystroke.modifiers,
                _ => {}
            }
        }
        let callback = self.state.borrow_mut().callbacks.input.take();
        let Some(mut callback) = callback else {
            return DispatchEventResult::default();
        };
        let result = callback(event);
        let mut state = self.state.borrow_mut();
        if state.callbacks.input.is_none() {
            state.callbacks.input = Some(callback);
        }
        result
    }
}

impl PlatformWindow for OffscreenPlatformWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(Point::default(), self.state.borrow().logical_size())
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.bounds())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.state.borrow().logical_size()
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let mut state = self.state.borrow_mut();
        let scale = state.scale_factor;
        state.size = size.to_device_pixels(scale);
    }

    fn scale_factor(&self) -> f32 {
        self.state.borrow().scale_factor
    }

    fn appearance(&self) -> WindowAppearance {
        WindowAppearance::Dark
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        None
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.state.borrow().mouse_position
    }

    fn modifiers(&self) -> Modifiers {
        self.state.borrow().modifiers
    }

    fn capslock(&self) -> crate::Capslock {
        crate::Capslock::default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.state.borrow_mut().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.state.borrow_mut().input_handler.take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self, _token: Option<&str>) -> bool {
        false
    }

    fn is_active(&self) -> bool {
        true
    }

    fn visibility(&self) -> WindowVisibility {
        WindowVisibility::Visible
    }

    fn is_hovered(&self) -> bool {
        true
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Transparent
    }

    fn set_title(&mut self, _title: &str) {}

    fn set_background_appearance(&self, _background_appearance: WindowBackgroundAppearance) {}

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {}

    fn is_fullscreen(&self) -> bool {
        false
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.state.borrow_mut().callbacks.request_frame = Some(callback);
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        self.state.borrow_mut().callbacks.input = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.state.borrow_mut().callbacks.active_status_change = Some(callback);
    }

    fn on_visibility_change(&self, _callback: Box<dyn FnMut(WindowVisibility)>) {}

    fn on_hover_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.state.borrow_mut().callbacks.resize = Some(callback);
    }

    fn on_moved(&self, _callback: Box<dyn FnMut()>) {}

    fn on_display_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.state.borrow_mut().callbacks.should_close = Some(callback);
    }

    fn on_hit_test_window_control(&self, callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
        self.state.borrow_mut().callbacks.hit_test_window_control = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.state.borrow_mut().callbacks.close = Some(callback);
    }

    fn on_appearance_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn draw(&self, scene: &Scene) {
        let mut state = self.state.borrow_mut();
        let size = state.size;
        match state.renderer.draw(scene, size) {
            Ok(()) => state.drew = true,
            Err(error) => state.last_error = Some(error),
        }
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.state.borrow().sprite_atlas.clone()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    #[cfg(target_os = "windows")]
    fn get_raw_handle(&self) -> windows::Win32::Foundation::HWND {
        windows::Win32::Foundation::HWND::default()
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn gpu_specs(&self) -> Option<crate::GpuSpecs> {
        None
    }
}

/// A window with no operating system window behind it. GPUI lays out and paints its view,
/// and the embedder's [`OffscreenRenderer`] draws the scene into a texture it owns.
///
/// Nothing runs on its own: [`OffscreenWindow::frame`] draws a frame when the view changed,
/// and [`OffscreenWindow::dispatch`] delivers input.
pub struct OffscreenWindow<V> {
    handle: WindowHandle<V>,
    control: OffscreenControl,
}

impl<V> Clone for OffscreenWindow<V> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            control: self.control.clone(),
        }
    }
}

impl<V: 'static + crate::Render> OffscreenWindow<V> {
    pub(crate) fn new(handle: WindowHandle<V>, control: OffscreenControl) -> Self {
        Self { handle, control }
    }

    /// Returns the handle of the window, for [`WindowHandle::update`].
    pub fn handle(&self) -> WindowHandle<V> {
        self.handle
    }

    /// Draws a frame when the view changed or an animation asked for one. Returns whether the
    /// renderer drew, or the error the renderer returned.
    pub fn frame(&self, cx: &mut App) -> Result<bool> {
        self.run_frame(false, cx)
    }

    /// Draws a frame whether or not the view changed, bypassing cached views.
    pub fn force_frame(&self, cx: &mut App) -> Result<bool> {
        self.run_frame(true, cx)
    }

    fn run_frame(&self, force: bool, cx: &mut App) -> Result<bool> {
        self.handle
            .update(cx, |_, window, cx| window.draw_offscreen_frame(force, cx))?;
        if let Some(error) = self.control.take_error() {
            return Err(error);
        }
        Ok(self.control.take_drew())
    }

    /// Changes the size of the drawing target and the scale factor.
    pub fn resize(&self, size: Size<DevicePixels>, scale_factor: f32, cx: &mut App) {
        self.control.resize(size, scale_factor);
        let _ = self.handle.update(cx, |_, window, _| window.refresh());
    }

    /// Delivers an input event to the window's view.
    pub fn dispatch(&self, event: PlatformInput) -> DispatchEventResult {
        self.control.dispatch(event)
    }
}

impl App {
    /// Opens a window that GPUI draws into `renderer` instead of the screen.
    pub fn open_offscreen_window<V: 'static + crate::Render>(
        &mut self,
        options: OffscreenWindowOptions,
        renderer: Box<dyn OffscreenRenderer>,
        build_root_view: impl FnOnce(&mut crate::Window, &mut App) -> crate::Entity<V>,
    ) -> Result<OffscreenWindow<V>> {
        if options.size.width.0 <= 0 || options.size.height.0 <= 0 {
            return Err(anyhow!("an offscreen window needs a size"));
        }
        let (platform_window, control) = OffscreenPlatformWindow::new(options, renderer);
        let bounds = platform_window.bounds();
        let handle = self.open_window_on(
            Box::new(platform_window),
            crate::window::WindowSetup::offscreen(bounds),
            build_root_view,
        )?;
        Ok(OffscreenWindow::new(handle, control))
    }
}
