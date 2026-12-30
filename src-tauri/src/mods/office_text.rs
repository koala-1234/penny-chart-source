//! 4.0.17 (user): files attached to a TradingAgents run. Word / PowerPoint / Excel / hwpx files are zips of XML that an AI engine
//! does not open by itself, so their text is taken out here and sent as a plain text file; every other type is sent as it is.
use super::attach_unzip::{entries, read_entry};
use regex::Regex;

/// Characters kept of one document (agent_bridge puts at most 100,000 in a prompt; engines that open the file see all of it).
const MAX_CHARS: usize = 300_000;

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}
fn unescape(s: &str) -> String {
    let num = re(r"&#(x[0-9A-Fa-f]{1,6}|[0-9]{1,7});").replace_all(s, |c: &regex::Captures| {
        let v = &c[1];
        let n = v.strip_prefix('x').map(|h| u32::from_str_radix(h, 16)).unwrap_or_else(|| v.parse());
        n.ok().and_then(char::from_u32).map(String::from).unwrap_or_default()
    });
    num.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}
/// The text of `<{ns}:t>` runs, a line per paragraph.
fn paragraphs(xml: &str, ns: &str) -> String {
    let token = re(&format!(r"(?s)<{ns}:t(?: [^>]*)?>(.*?)</{ns}:t>|<{ns}:tab ?/>|<{ns}:br ?/>|</{ns}:p>"));
    let tags = re(r"<[^>]*>");
    let mut out = String::new();
    for c in token.captures_iter(xml) {
        match c.get(1) {
            Some(m) => out.push_str(&unescape(&tags.replace_all(m.as_str(), ""))),
            None if c[0].contains(":tab") => out.push('\t'),
            None => out.push('\n'),
        }
    }
    out
}
/// "BC12" -> 54 (zero-based column)
fn column(cell: &str) -> usize {
    cell.bytes().take_while(u8::is_ascii_uppercase).take(3).fold(0, |n, b| n * 26 + (b - b'A') as usize + 1).saturating_sub(1)
}
fn sheet(xml: &str, shared: &[String]) -> String {
    let (row, cell) = (re(r"(?s)<row[ >].*?</row>"), re(r#"(?s)<c((?: [^>]*?)?)(?:/>|>(.*?)</c>)"#));
    let (at, ty, val, txt) = (re(r#" r="([A-Z]+)[0-9]+""#), re(r#" t="(\w+)""#), re(r"(?s)<v(?: [^>]*)?>(.*?)</v>"), re(r"(?s)<t(?: [^>]*)?>(.*?)</t>"));
    let mut out = String::new();
    for r in row.find_iter(xml) {
        let mut line: Vec<String> = vec![];
        for c in cell.captures_iter(r.as_str()) {
            let (attr, body) = (&c[1], c.get(2).map(|m| m.as_str()).unwrap_or(""));
            let raw = val.captures(body).map(|v| v[1].to_string());
            let v = match ty.captures(attr).map(|t| t[1].to_string()).as_deref() {
                Some("s") => raw.and_then(|v| v.trim().parse::<usize>().ok()).and_then(|i| shared.get(i).cloned()).unwrap_or_default(),
                Some("inlineStr") => txt.captures_iter(body).map(|t| unescape(&t[1])).collect(),
                _ => unescape(&raw.unwrap_or_default()),
            };
            if v.is_empty() {
                continue;
            }
            // an empty cell keeps its place, so the columns stay in line (far-away columns are not padded)
            let want = at.captures(attr).map(|a| column(&a[1])).unwrap_or(line.len());
            while line.len() < want.min(200) {
                line.push(String::new());
            }
            line.push(v.replace(['\t', '\r', '\n'], " "));
        }
        if !line.is_empty() {
            out.push_str(&line.join("\t"));
            out.push('\n');
        }
        if out.len() > MAX_CHARS * 4 {
            break;
        }
    }
    out
}
/// Is this a document whose text has to be taken out?
pub fn is_office(name: &str) -> bool {
    re(r"(?i)\.(docx|pptx|xlsx|xlsm|hwpx)$").is_match(name)
}
/// The text of a .docx / .pptx / .xlsx / .hwpx file; an error when it is damaged, password-protected or has no text.
pub fn extract(name: &str, buf: &[u8]) -> Result<String, String> {
    let list = entries(buf)?;
    let read = |n: &str| list.iter().find(|e| e.name == n).map(|e| read_entry(buf, e)).transpose().map(|b| b.map(|b| String::from_utf8_lossy(&b).into_owned()));
    // numbered parts (slide2.xml before slide10.xml)
    let parts = |p: &str| {
        let r = re(p);
        let mut v: Vec<(u32, String)> = list.iter().filter_map(|e| r.captures(&e.name).map(|c| (c[1].parse().unwrap_or(0), e.name.clone()))).collect();
        v.sort();
        v
    };
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    let mut out = String::new();
    match ext.as_str() {
        "docx" => out = paragraphs(&read("word/document.xml")?.unwrap_or_default(), "w"),
        "pptx" => {
            for (n, f) in parts(r"^ppt/slides/slide([0-9]+)\.xml$") {
                out.push_str(&format!("[Slide {n}]\n{}\n", paragraphs(&read(&f)?.unwrap_or_default(), "a")));
            }
        }
        "hwpx" => {
            for (_, f) in parts(r"^Contents/section([0-9]+)\.xml$") {
                out.push_str(&paragraphs(&read(&f)?.unwrap_or_default(), "hp"));
            }
        }
        _ => {
            let (si, txt, phonetic) = (re(r"(?s)<si[ >].*?</si>|<si ?/>"), re(r"(?s)<t(?: [^>]*)?>(.*?)</t>"), re(r"(?s)<rPh[ >].*?</rPh>"));
            let shared: Vec<String> = si
                .find_iter(&read("xl/sharedStrings.xml")?.unwrap_or_default())
                .map(|m| txt.captures_iter(&phonetic.replace_all(m.as_str(), "")).map(|t| unescape(&t[1])).collect())
                .collect();
            for (n, f) in parts(r"^xl/worksheets/sheet([0-9]+)\.xml$") {
                let s = sheet(&read(&f)?.unwrap_or_default(), &shared);
                if !s.is_empty() {
                    out.push_str(&format!("[Sheet {n}] (tab separated; a date can appear as Excel's serial day number)\n{s}\n"));
                }
            }
        }
    }
    if out.trim().is_empty() {
        return Err("no text".into());
    }
    let full = out.chars().count();
    if full > MAX_CHARS {
        out = out.chars().take(MAX_CHARS).collect();
        out.push_str(&format!("\n[cut here: {MAX_CHARS} of {full} characters]"));
    }
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    /// a zip with stored (uncompressed) entries
    pub fn zip(files: &[(&str, &str)]) -> Vec<u8> {
        let (mut out, mut dir) = (vec![], vec![]);
        for (name, body) in files {
            let (at, n, len) = (out.len() as u32, name.len() as u16, (body.len() as u32).to_le_bytes());
            let mut head = vec![];
            for v in [20u16, 0x800, 0, 0, 0] {
                head.extend(v.to_le_bytes());
            }
            head.extend([0u8; 4]);
            head.extend(len);
            head.extend(len);
            head.extend(n.to_le_bytes());
            head.extend([0u8; 2]);
            out.extend(0x04034b50u32.to_le_bytes());
            out.extend(&head);
            out.extend(name.as_bytes());
            out.extend(body.as_bytes());
            dir.extend(0x02014b50u32.to_le_bytes());
            dir.extend(20u16.to_le_bytes());
            dir.extend(&head);
            dir.extend([0u8; 10]);
            dir.extend(at.to_le_bytes());
            dir.extend(name.as_bytes());
        }
        let (start, count) = (out.len() as u32, files.len() as u16);
        out.extend(&dir);
        out.extend(0x06054b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend((dir.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0u8; 2]);
        out
    }
    #[test]
    fn word_powerpoint_hwpx() {
        let d = zip(&[("word/document.xml", r#"<w:document><w:p><w:r><w:t xml:space="preserve">매출 </w:t></w:r><w:r><w:t>R&amp;D &#8364;5</w:t></w:r></w:p><w:p><w:r><w:tab/><w:t>둘째</w:t></w:r></w:p></w:document>"#)]);
        assert_eq!(extract("보고서.DOCX", &d).unwrap(), "매출 R&D €5\n\t둘째\n");
        let p = zip(&[("ppt/slides/slide10.xml", "<a:p><a:r><a:t>ten</a:t></a:r></a:p>"), ("ppt/slides/slide2.xml", "<a:p><a:r><a:t>two</a:t></a:r></a:p>")]);
        let t = extract("a.pptx", &p).unwrap();
        assert!(t.find("two").unwrap() < t.find("ten").unwrap());
        let h = zip(&[("Contents/section0.xml", "<hp:p id=\"1\"><hp:run><hp:t>한글 문서</hp:t></hp:run></hp:p>")]);
        assert_eq!(extract("a.hwpx", &h).unwrap(), "한글 문서\n");
    }
    #[test]
    fn excel_keeps_columns() {
        let x = zip(&[
            ("xl/sharedStrings.xml", "<sst><si><t>분기</t></si><si><r><t>매</t></r><r><t>출</t></r></si></sst>"),
            ("xl/worksheets/sheet1.xml", r#"<sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1" s="2" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>3Q</t></is></c><c r="B2" s="1"/><c r="C2"><f>1+1</f><v>2.5</v></c></row></sheetData>"#),
        ]);
        let t = extract("a.xlsx", &x).unwrap();
        assert!(t.contains("분기\t\t매출\n3Q\t\t2.5\n"), "{t}");
        assert_eq!((column("A"), column("Z"), column("AA")), (0, 25, 26));
    }
    #[test]
    fn damaged_or_empty_is_an_error() {
        assert!(extract("a.docx", b"not a zip").is_err());
        assert!(extract("a.docx", &zip(&[("other.xml", "x")])).is_err());
    }
}
