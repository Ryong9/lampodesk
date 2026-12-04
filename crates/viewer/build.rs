//! On Windows, gives the executable lampodesk's icon.
fn main() {
    // The viewer's own icon: a lit screen, as its window shows once the other machine is.
    lampodesk_icon::build::windows_executable_as(&lampodesk_icon::Look::viewer(lampodesk_icon::Link::Connected));
}
