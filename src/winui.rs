use std::ffi::c_void;

use windows::Foundation::EventHandler;
use windows::core::{
    GUID, HRESULT, IInspectable_Vtbl, IUnknown, Interface, Result, RuntimeName, RuntimeType,
    factory,
};

struct CompositionTarget;

impl RuntimeName for CompositionTarget {
    const NAME: &'static str = "Microsoft.UI.Xaml.Media.CompositionTarget";
}

#[repr(transparent)]
#[derive(Clone)]
struct ICompositionTargetStatics(IUnknown);

unsafe impl Interface for ICompositionTargetStatics {
    type Vtable = ICompositionTargetStaticsVtbl;
    const IID: GUID = GUID::from_u128(0x12a4be6f_6db1_5165_b622_d57ab782745b);
}

#[repr(C)]
struct ICompositionTargetStaticsVtbl {
    base: IInspectable_Vtbl,
    add_rendering: usize,
    remove_rendering: usize,
    add_rendered: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> HRESULT,
    remove_rendered: unsafe extern "system" fn(*mut c_void, i64) -> HRESULT,
}

#[repr(transparent)]
#[derive(Clone)]
struct RenderedEventArgs(IUnknown);

unsafe impl Interface for RenderedEventArgs {
    type Vtable = IInspectable_Vtbl;
    const IID: GUID = GUID::from_u128(0xb268b885_118d_5b66_8099_3b6bb8644726);
}

impl RuntimeType for RenderedEventArgs {
    const SIGNATURE: windows::core::imp::ConstBuffer = windows::core::imp::ConstBuffer::from_slice(
        b"rc(Microsoft.UI.Xaml.Media.RenderedEventArgs;{b268b885-118d-5b66-8099-3b6bb8644726})",
    );
}

pub struct RenderedSubscription {
    target: ICompositionTargetStatics,
    token: i64,
}

impl RenderedSubscription {
    pub fn subscribe(callback: impl Fn() -> Result<()> + Send + 'static) -> Result<Self> {
        let target = factory::<CompositionTarget, ICompositionTargetStatics>()?;
        let handler = EventHandler::<RenderedEventArgs>::new(move |_, _| callback());
        let mut token = 0;

        unsafe {
            (target.vtable().add_rendered)(target.as_raw(), handler.as_raw(), &mut token).ok()?;
        }

        Ok(Self { target, token })
    }
}

impl Drop for RenderedSubscription {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.target.vtable().remove_rendered)(self.target.as_raw(), self.token);
        }
    }
}
