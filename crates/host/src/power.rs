//! Power assertions owned by one authenticated macOS sharing session.

use objc2_core_foundation::CFString;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionCreateWithName(kind: &CFString, level: u32, name: &CFString, id: &mut u32) -> i32;
    fn IOPMAssertionDeclareUserActivity(name: &CFString, user_type: u32, id: &mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

pub(crate) struct SessionPower {
    display: u32,
    activity: u32,
}

impl SessionPower {
    pub(crate) fn acquire() -> Self {
        const LEVEL_ON: u32 = 255;
        const REMOTE_USER: u32 = 1;
        let name = CFString::from_str("lampodesk remote desktop session");
        let kind = CFString::from_str("PreventUserIdleDisplaySleep");
        let mut assertions = Self { display: 0, activity: 0 };
        // A display-idle assertion also prevents system idle sleep. Declaring the
        // remote user active once asks macOS to light a display that is already off.
        let status = unsafe { IOPMAssertionCreateWithName(&kind, LEVEL_ON, &name, &mut assertions.display) };
        if status != 0 {
            log::warn!("could not prevent idle display sleep ({status:#x})");
            assertions.display = 0;
        }
        let status = unsafe { IOPMAssertionDeclareUserActivity(&name, REMOTE_USER, &mut assertions.activity) };
        if status != 0 {
            log::warn!("could not declare remote user activity ({status:#x})");
            assertions.activity = 0;
        }
        assertions
    }
}

impl Drop for SessionPower {
    fn drop(&mut self) {
        for id in [self.activity, self.display] {
            if id != 0 {
                unsafe { IOPMAssertionRelease(id) };
            }
        }
    }
}
