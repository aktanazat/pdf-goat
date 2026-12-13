//! A shading whose mesh the memory available cannot hold. This test holds nearly all of that
//! memory while it runs, so it lives in its own test binary, where no other test runs beside it.

use pdf_core::Document;
use pdf_interp::{Device, RunOptions, run_page_contents};

struct Nothing;
impl Device for Nothing {}

/// One page painting `/Sh sh`, a Coons patch mesh of `patches` patches at one bit a
/// coordinate and component, every flag 0: thirty bits a patch, all zero.
fn mesh_page(patches: usize) -> Document {
    let mesh = vec![0u8; (patches * 30).div_ceil(8)];
    let mut data = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    let mut object = |data: &mut Vec<u8>, body: &[u8]| {
        offsets.push(data.len());
        data.extend_from_slice(format!("{} 0 obj\n", offsets.len()).as_bytes());
        data.extend_from_slice(body);
        data.extend_from_slice(b"\nendobj\n");
    };
    object(&mut data, b"<< /Type /Catalog /Pages 2 0 R >>");
    object(&mut data, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    object(
        &mut data,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /Shading << /Sh 5 0 R >> >> >>",
    );
    object(&mut data, b"<< /Length 5 >>\nstream\n/Sh sh\nendstream");
    let mut shading = format!(
        "<< /ShadingType 6 /ColorSpace /DeviceGray /BitsPerCoordinate 1 /BitsPerComponent 1 /BitsPerFlag 2 /Decode [0 100 0 100 0 1] /Length {} >>\nstream\n",
        mesh.len()
    )
    .into_bytes();
    shading.extend_from_slice(&mesh);
    shading.extend_from_slice(b"\nendstream");
    object(&mut data, &shading);
    let xref = data.len();
    data.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
    );
    for offset in &offsets {
        data.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    data.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    Document::load(data).expect("fixture document")
}

#[test]
fn a_mesh_bigger_than_the_memory_left_fails_saying_how_much_it_needs() {
    // A million patches take 640 MB once read; with all but 10 MiB of the memory available
    // held, the mesh cannot grow past a few MiB. The page fails naming both numbers, where
    // the shading used to be left out of the page without a word.
    let doc = mesh_page(1_000_000);
    let page = doc.page(0).expect("page");
    let available = pdf_host::memory::available();
    let held = pdf_host::memory::claim(available.saturating_sub(10 << 20)).expect("hold");
    let result = run_page_contents(&doc, &page, &mut Nothing, &RunOptions::default());
    drop(held);
    let error = result.expect_err("the mesh does not fit");
    let text = error.to_string();
    assert!(
        text.starts_with("a shading's mesh needs") && text.ends_with("is available"),
        "{text}"
    );
}
