//! Draws pages with WebRender's own software renderer.
//!
//! `servo::SoftwareRenderingContext` asks the system for OpenGL: on Linux that
//! needs libwayland, EGL and Mesa, which a server has no reason to have
//! installed, and Mesa brings LLVM into the process. SWGL is the software
//! renderer Firefox uses on machines without a usable GPU. It is compiled in,
//! needs nothing from the system and draws the same shaders.
//!
//! There is no OpenGL for the page itself: `getContext("webgl")` answers
//! `null`, as in any browser without a GPU.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use dpi::PhysicalSize;
use gleam::gl::{self, Gl};
use servo::{DeviceIntRect, RenderingContext, RgbaImage};

pub struct BuiltinRenderingContext {
    context: swgl::Context,
    gl: Rc<dyn Gl>,
    size: Cell<PhysicalSize<u32>>,
}

impl BuiltinRenderingContext {
    pub fn new(size: PhysicalSize<u32>) -> Self {
        let context = swgl::Context::create();
        context.make_current();
        let this = Self {
            context,
            gl: Rc::new(context),
            size: Cell::new(size),
        };
        this.allocate(size);
        this
    }

    /// Give the default framebuffer its memory; SWGL owns it.
    fn allocate(&self, size: PhysicalSize<u32>) {
        self.context.make_current();
        self.context.init_default_framebuffer(
            0,
            0,
            size.width as i32,
            size.height as i32,
            0,
            std::ptr::null_mut(),
        );
    }
}

impl Drop for BuiltinRenderingContext {
    fn drop(&mut self) {
        self.context.destroy();
    }
}

impl RenderingContext for BuiltinRenderingContext {
    fn prepare_for_rendering(&self) {
        self.gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
    }

    fn read_to_image(&self, area: DeviceIntRect) -> Option<RgbaImage> {
        self.gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
        let (width, height) = (area.width(), area.height());
        let pixels = self.gl.read_pixels(
            area.min.x,
            area.min.y,
            width,
            height,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
        );
        // OpenGL counts lines from the bottom.
        let line = usize::try_from(width).ok()? * 4;
        let upright: Vec<u8> = pixels
            .chunks_exact(line.max(1))
            .rev()
            .flatten()
            .copied()
            .collect();
        RgbaImage::from_raw(width as u32, height as u32, upright)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if size.width > 0 && size.height > 0 && self.size.replace(size) != size {
            self.allocate(size);
        }
    }

    /// Nobody watches: a picture is read from the framebuffer.
    fn present(&self) {}

    fn make_current(&self) -> Result<(), surfman::Error> {
        self.context.make_current();
        Ok(())
    }

    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        Rc::clone(&self.gl)
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        // Only an embedder that draws into its own window asks for it.
        unreachable!("the software renderer has no glow interface")
    }
}
