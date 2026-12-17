use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_bool::CefBool;
use crate::client::Inner;
use crate::select_popup::ViewPoint;
use jfn_platform_abi::{JfnRect, PlatformError};

#[derive(Clone)]
pub struct JfnRenderHandlerBuilder {
    pub(super) inner: Arc<Inner>,
    pub(super) cef: CefObject<cef::sys::_cef_render_handler_t, Self>,
}

impl cef::WrapRenderHandler for JfnRenderHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_render_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnRenderHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplRenderHandler for JfnRenderHandlerBuilder {
    fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
        let Some(r) = rect else { return };
        let (w, h) = self.inner.view_size();
        r.x = 0;
        r.y = 0;
        r.width = w;
        r.height = h;
    }
    fn screen_info(
        &self,
        _browser: Option<&mut Browser>,
        screen_info: Option<&mut ScreenInfo>,
    ) -> c_int {
        let Some(si) = screen_info else {
            return CefBool::False.into();
        };
        let Some((scale, w, h)) = self.inner.screen_info_values() else {
            return CefBool::False.into();
        };
        si.device_scale_factor = scale.as_f32();
        si.rect = Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        si.available_rect = si.rect.clone();
        CefBool::True.into()
    }
    fn on_popup_show(&self, _browser: Option<&mut Browser>, show: c_int) {
        self.inner
            .on_popup_show(CefBool::from(show) == CefBool::True);
    }
    fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
        let Some(r) = rect else { return };
        self.inner
            .on_popup_size(ViewPoint { x: r.x, y: r.y }, r.width, r.height);
    }
    fn on_paint(
        &self,
        _browser: Option<&mut Browser>,
        type_: PaintElementType,
        dirty_rects: Option<&[Rect]>,
        buffer: *const u8,
        width: c_int,
        height: c_int,
    ) {
        let kind: sys::cef_paint_element_type_t = type_.into();
        let is_popup = match kind {
            sys::cef_paint_element_type_t::PET_POPUP => true,
            sys::cef_paint_element_type_t::PET_VIEW => false,
            kind => {
                self.inner.surface().platform().failed(PlatformError::new(
                    "browser paint",
                    format!("CEF painted an unknown element {kind:?}"),
                ));
                return;
            }
        };
        let rects: Vec<JfnRect> = dirty_rects.map_or_default(|d| {
            d.iter()
                .map(|r| JfnRect {
                    x: r.x,
                    y: r.y,
                    w: r.width,
                    h: r.height,
                })
                .collect()
        });
        self.inner.on_paint(is_popup, &rects, buffer, width, height);
    }
    fn on_accelerated_paint(
        &self,
        _browser: Option<&mut Browser>,
        type_: PaintElementType,
        _dirty_rects: Option<&[Rect]>,
        info: Option<&AcceleratedPaintInfo>,
    ) {
        let kind: sys::cef_paint_element_type_t = type_.into();
        let is_popup = match kind {
            sys::cef_paint_element_type_t::PET_POPUP => true,
            sys::cef_paint_element_type_t::PET_VIEW => false,
            kind => {
                self.inner.surface().platform().failed(PlatformError::new(
                    "browser paint",
                    format!("CEF painted an unknown element {kind:?}"),
                ));
                return;
            }
        };
        let Some(info) = info else {
            self.inner.surface().platform().failed(PlatformError::new(
                "browser accelerated paint",
                "CEF described no frame",
            ));
            return;
        };
        self.inner.on_accelerated_paint(is_popup, info);
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_render_handler_t {
        self.cef.raw()
    }
}
