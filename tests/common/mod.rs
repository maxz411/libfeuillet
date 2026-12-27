/// A PDF of `objects`, numbered from 1, the first its catalog.
pub fn pdf(objects: &[impl std::fmt::Display]) -> Vec<u8> {
    let mut pdf = "%PDF-1.7\n".to_string();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        pdf.len()
    ));
    pdf.into_bytes()
}
