//! Embeds libmpv in the main window on Linux: a GtkGLArea driven by mpv's
//! render API sits underneath the transparent webview. Works on Wayland and X11.
//!
//! All public functions except the redraw callback must run on the GTK main thread.

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void, CString};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use gtk::prelude::*;
use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use libmpv2_sys::mpv_handle;

use crate::mpv_core::{map_css_geometry, MpvGeometry};

struct Embed {
    area: gtk::GLArea,
    render: Rc<RefCell<Option<RenderContext>>>,
}

thread_local! {
    // The GLArea is created once and reused across mpv restarts.
    static EMBED: RefCell<Option<Embed>> = const { RefCell::new(None) };
}

static REDRAW_PENDING: AtomicBool = AtomicBool::new(false);

/// Move the webview into a GtkOverlay with a GLArea as the bottom layer.
fn create_area(vbox: &gtk::Box) -> Result<Embed, String> {
    let webview = vbox
        .children()
        .into_iter()
        .next()
        .ok_or("main window has no webview")?;
    let overlay = gtk::Overlay::new();
    let area = gtk::GLArea::new();
    area.set_has_alpha(false);
    area.set_auto_render(true);

    vbox.remove(&webview);
    overlay.add(&area);
    overlay.add_overlay(&webview);
    vbox.pack_start(&overlay, true, true, 0);
    overlay.show();
    area.show();
    webview.grab_focus();

    let render: Rc<RefCell<Option<RenderContext>>> = Rc::default();
    let render_cb = render.clone();
    let logged = Cell::new(false);
    area.connect_render(move |area, _| {
        if let Some(ctx) = render_cb.borrow().as_ref() {
            let scale = area.scale_factor();
            let w = area.allocated_width() * scale;
            let h = area.allocated_height() * scale;
            // GtkGLArea draws into its own framebuffer, not 0.
            let fbo = current_fbo();
            if let Err(e) = ctx.render::<()>(fbo, w, h, true) {
                if !logged.replace(true) {
                    log::error!("[ynotv::mpv_linux] render failed: {:?}", e);
                }
            }
        }
        gtk::glib::Propagation::Stop
    });

    Ok(Embed { area, render })
}

pub fn install(mpv_ctx: NonNull<mpv_handle>, vbox: &gtk::Box) -> Result<(), String> {
    uninstall();
    EMBED.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(create_area(vbox)?);
        }
        let embed = slot.as_ref().expect("just created");

        embed.area.realize();
        embed.area.make_current();
        if let Some(e) = embed.area.error() {
            return Err(format!("OpenGL context: {}", e));
        }

        let params: Vec<RenderParam<()>> = vec![
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams::<()> {
                get_proc_address,
                ctx: (),
            }),
        ];
        // SAFETY: the caller keeps the mpv handle alive until `uninstall`.
        let handle = unsafe { &mut *mpv_ctx.as_ptr() };
        let mut ctx =
            RenderContext::new(handle, params).map_err(|e| format!("render init: {:?}", e))?;
        ctx.set_update_callback(schedule_redraw);
        *embed.render.borrow_mut() = Some(ctx);
        embed.area.queue_render();
        log::info!("[ynotv::mpv_linux] installed OpenGL embed");
        Ok(())
    })
}

/// Free the render context. Must happen before the mpv handle is destroyed.
pub fn uninstall() {
    EMBED.with(|slot| {
        if let Some(embed) = slot.borrow().as_ref() {
            embed.area.make_current();
            embed.render.borrow_mut().take();
            embed.area.queue_render();
        }
    });
}

/// Position the video inside the window. `None` fills it.
pub fn resize_to(css: Option<MpvGeometry>) {
    EMBED.with(|slot| {
        let slot = slot.borrow();
        let Some(embed) = slot.as_ref() else { return };
        let area = &embed.area;
        let (mut left, mut top, mut right, mut bottom) = (0, 0, 0, 0);
        if let (Some(css), Some(parent)) = (css, area.parent()) {
            let pw = parent.allocated_width() as f64;
            let ph = parent.allocated_height() as f64;
            let g = map_css_geometry(&css, pw, ph);
            left = g.x.round().max(0.0) as i32;
            top = g.y.round().max(0.0) as i32;
            right = (pw - g.x - g.width).round().max(0.0) as i32;
            bottom = (ph - g.y - g.height).round().max(0.0) as i32;
        }
        area.set_margin_start(left);
        area.set_margin_top(top);
        area.set_margin_end(right);
        area.set_margin_bottom(bottom);
        area.queue_render();
    });
}

/// Called by mpv from its own thread whenever a new frame is ready.
fn schedule_redraw() {
    if REDRAW_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    gtk::glib::idle_add_once(|| {
        REDRAW_PENDING.store(false, Ordering::Release);
        EMBED.with(|slot| {
            if let Some(embed) = slot.borrow().as_ref() {
                embed.area.queue_render();
            }
        });
    });
}

extern "C" {
    fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}
const RTLD_LAZY: i32 = 1;

type GetProc = unsafe extern "C" fn(*const c_char) -> *mut c_void;

fn lookup(lib: &std::ffi::CStr, name: &std::ffi::CStr) -> *mut c_void {
    unsafe {
        let handle = dlopen(lib.as_ptr(), RTLD_LAZY);
        if handle.is_null() {
            return std::ptr::null_mut();
        }
        dlsym(handle, name.as_ptr())
    }
}

/// GTK uses EGL on Wayland and GLX on X11; ask whichever owns the current context.
fn get_proc_address(_ctx: &(), name: &str) -> *mut c_void {
    let Ok(name) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    let current = lookup(c"libEGL.so.1", c"eglGetCurrentContext");
    let is_egl = !current.is_null() && unsafe {
        let current: unsafe extern "C" fn() -> *mut c_void = std::mem::transmute(current);
        !current().is_null()
    };
    let getter = if is_egl {
        lookup(c"libEGL.so.1", c"eglGetProcAddress")
    } else {
        lookup(c"libGL.so.1", c"glXGetProcAddressARB")
    };
    if getter.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let getter: GetProc = std::mem::transmute(getter);
        getter(name.as_ptr())
    }
}

fn current_fbo() -> i32 {
    const GL_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
    let ptr = get_proc_address(&(), "glGetIntegerv");
    let mut fbo = 0;
    if !ptr.is_null() {
        unsafe {
            let get: unsafe extern "C" fn(u32, *mut i32) = std::mem::transmute(ptr);
            get(GL_FRAMEBUFFER_BINDING, &mut fbo);
        }
    }
    fbo
}
