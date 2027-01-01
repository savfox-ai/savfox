#[path = "../../src/test_backend.rs"]
mod inner;

pub(crate) use inner::VT100Backend;

#[test]
fn resize_updates_backend_dimensions() {
    use ratatui::backend::Backend;
    let mut backend = VT100Backend::new(40, 10);
    backend.set_size(80, 24);
    let size = backend.size().expect("read terminal size");
    assert_eq!((size.width, size.height), (80, 24));
}
