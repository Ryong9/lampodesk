//! Gives the executable its icon (Windows) and this build's version in what the system shows of
//! the file.
fn main() {
    // The viewer's own icon: a lit screen, as its window shows once the other machine is.
    lampodesk_icon::build::executable_as(&lampodesk_icon::Look::viewer(lampodesk_icon::Link::Connected));
}
