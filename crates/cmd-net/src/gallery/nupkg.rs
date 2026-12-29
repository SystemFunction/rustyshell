//! Package files: reading the description, unpacking and packing.

use super::feed::{safe_id, words, Dep, Kind, Pkg};
use super::version::{Range, Ver};
use crate::auth;
use crate::xml;
use crate::zip::{self, Entry, Level, Source, Writer};
use rsh_core::datetime::DateTime;
use rsh_core::dotnet::text::{escape_uri, unescape_uri};
use std::fs::File;
use std::io::{Error, Result};
use std::path::{Path, PathBuf};

fn local(n: &str) -> String {
    unescape_uri(&n.replace('\\', "/"), false)
}
/// Parts that describe the package and are not content.
fn meta(n: &str) -> bool {
    let l = local(n).to_ascii_lowercase();
    l.starts_with("_rels/") || l.starts_with("package/") || l == "[content_types].xml" || l == ".signature.p7s" || !l.contains('/') && l.ends_with(".nuspec")
}

/// The `.nuspec` file of a package.
pub fn spec(z: &mut Source) -> Result<Option<Pkg>> {
    let (l, _) = zip::read_directory(z)?;
    let Some(e) = l.iter().find(|e| !e.name.contains(['/', '\\']) && e.name.to_ascii_lowercase().ends_with(".nuspec") && e.size < 16 << 20) else { return Ok(None) };
    let t = String::from_utf8_lossy(&zip::unpack_vec(z, e)?).into_owned();
    Ok(parse(&t))
}

fn parse(t: &str) -> Option<Pkg> {
    let doc = xml::parse(t)?;
    let m = doc.elems().next()?.child("metadata")?.clone();
    let t = |n: &str| m.child_text(n);
    let mut deps: Vec<Dep> = vec![];
    if let Some(d) = m.child("dependencies") {
        let flat = d.elems().filter(|e| e.local() == "dependency").chain(d.elems().filter(|e| e.local() == "group").flat_map(|g| g.elems()));
        for x in flat {
            let (Some(name), Some(range)) = (x.attr("id").filter(|n| safe_id(n)), Range::parse(x.attr("version").unwrap_or(""))) else { continue };
            if !deps.iter().any(|k| k.name.eq_ignore_ascii_case(name)) {
                deps.push(Dep { name: name.into(), range });
            }
        }
    }
    let mut p = Pkg {
        id: Some(t("id")).filter(|i| safe_id(i))?,
        ver: Ver::parse(&t("version"))?,
        authors: t("authors"),
        owners: t("owners"),
        copyright: t("copyright"),
        description: t("description"),
        icon: t("iconUrl"),
        license: t("licenseUrl"),
        project: t("projectUrl"),
        notes: t("releaseNotes"),
        ask_license: t("requireLicenseAcceptance").eq_ignore_ascii_case("true"),
        tags: words(&t("tags")),
        deps,
        ..Default::default()
    };
    p.kind = if p.has_tag("PSScript") {
        Kind::Script
    } else if p.has_tag("PSModule") {
        Kind::Module
    } else {
        Kind::Nupkg
    };
    Some(p)
}

/// Unpacks the content below `dir`; every path is checked to stay inside.
pub fn unpack(b: Vec<u8>, dir: &Path, tick: &mut dyn FnMut() -> bool) -> Result<()> {
    let mut z = zip::memory(b);
    let (l, _) = zip::read_directory(&mut z)?;
    std::fs::create_dir_all(dir)?;
    for e in l.iter().filter(|e| !meta(&e.name)) {
        // Part names are percent-encoded. They are decoded before the check.
        let e = Entry { name: local(&e.name), ..e.clone() };
        zip::extract(&mut z, &e, dir, false, tick)?;
    }
    Ok(())
}

pub fn xml_text(t: &str) -> String {
    let mut o = String::with_capacity(t.len());
    for c in t.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            // Not allowed in XML at all.
            c if c < ' ' && !matches!(c, '\t' | '\r' | '\n') => {}
            c => o.push(c),
        }
    }
    o
}

const HEAD: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n";

/// Text of the `.nuspec` file. `None` leaves an element out.
pub fn spec_text(p: &Pkg, empty: bool) -> String {
    let ns = if p.deps.is_empty() && p.ver.pre.is_empty() { "2010/07" } else { "2013/05" };
    let mut o = format!("{HEAD}<package xmlns=\"http://schemas.microsoft.com/packaging/{ns}/nuspec.xsd\">\r\n  <metadata>\r\n");
    let mut add = |n: &str, v: &str, always: bool| {
        if always || !v.is_empty() {
            o += &format!("    <{n}>{}</{n}>\r\n", xml_text(v));
        }
    };
    add("id", &p.id, true);
    add("version", &p.ver.norm(), true);
    add("authors", &p.authors, true);
    add("requireLicenseAcceptance", if p.ask_license { "true" } else { "false" }, true);
    add("licenseUrl", &p.license, false);
    add("projectUrl", &p.project, false);
    add("iconUrl", &p.icon, false);
    add("description", &p.description, true);
    add("releaseNotes", &p.notes, empty);
    add("copyright", &p.copyright, empty);
    add("tags", &p.tags.join(" "), false);
    if !p.deps.is_empty() {
        o += "    <dependencies>\r\n";
        for d in &p.deps {
            // A lower bound alone is written as a bare version.
            let r = &d.range;
            let v = match (&r.min, &r.max) {
                (None, None) => String::new(),
                (Some(a), None) if r.min_in => format!(" version=\"{}\"", a.norm()),
                (Some(a), Some(b)) if a == b => format!(" version=\"[{}]\"", a.norm()),
                _ => format!(" version=\"{}\"", r),
            };
            o += &format!("      <dependency id=\"{}\"{v} />\r\n", xml_text(&d.name));
        }
        o += "    </dependencies>\r\n";
    }
    o + "  </metadata>\r\n</package>"
}

/// All files below a folder with their names inside the package.
pub fn tree(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    fn walk(d: &Path, at: &str, o: &mut Vec<(String, PathBuf)>) -> Result<()> {
        let mut l: Vec<_> = std::fs::read_dir(d)?.collect::<Result<_>>()?;
        l.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());
        for e in l {
            let n = format!("{at}{}", e.file_name().to_string_lossy());
            let t = e.file_type()?;
            if t.is_dir() {
                walk(&e.path(), &format!("{n}/"), o)?;
            } else if t.is_file() {
                o.push((n, e.path()));
            }
        }
        Ok(())
    }
    let mut o = vec![];
    walk(dir, "", &mut o)?;
    Ok(o)
}

/// Writes a package. The file appears only when it is complete.
pub fn pack(out: &Path, p: &Pkg, files: &[(String, PathBuf)], empty: bool, tick: &mut dyn FnMut() -> bool) -> Result<()> {
    let spec_name = format!("{}.nuspec", p.id);
    let id = |t: &str| format!("R{}", auth::hex(&auth::hash("SHA512", t.as_bytes())[..8]).to_uppercase());
    let core = "/package/services/metadata/core-properties/nuget.psmdcp";
    let rels = format!(
        "{HEAD}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\r\n  <Relationship Type=\"http://schemas.microsoft.com/packaging/2010/07/manifest\" Target=\"/{0}\" Id=\"{1}\" />\r\n  <Relationship Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"{core}\" Id=\"{2}\" />\r\n</Relationships>",
        xml_text(&spec_name),
        id(&format!("/{spec_name}")),
        id(core)
    );
    let mut ext: Vec<String> = vec![];
    let mut whole: Vec<&str> = vec![];
    for (n, _) in files {
        match n.rsplit('/').next().and_then(|f| f.rsplit_once('.')) {
            Some((_, e)) if !e.is_empty() => {
                let e = e.to_lowercase();
                if !ext.contains(&e) && !["rels", "psmdcp", "nuspec"].contains(&e.as_str()) {
                    ext.push(e);
                }
            }
            _ => whole.push(n),
        }
    }
    let mut types = format!("{HEAD}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\r\n");
    for (e, t) in [("rels", "application/vnd.openxmlformats-package.relationships+xml"), ("psmdcp", "application/vnd.openxmlformats-package.core-properties+xml"), ("nuspec", "application/octet")] {
        types += &format!("  <Default Extension=\"{e}\" ContentType=\"{t}\" />\r\n");
    }
    for e in &ext {
        types += &format!("  <Default Extension=\"{}\" ContentType=\"application/octet\" />\r\n", xml_text(e));
    }
    let encode = |n: &str| n.split('/').map(|s| escape_uri(s, false)).collect::<Vec<_>>().join("/");
    for n in whole {
        types += &format!("  <Override PartName=\"/{}\" ContentType=\"application/octet\" />\r\n", encode(n));
    }
    types += "</Types>";
    let props = format!(
        "{HEAD}<coreProperties xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xmlns=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\">\r\n  <dc:creator>{}</dc:creator>\r\n  <dc:description>{}</dc:description>\r\n  <dc:identifier>{}</dc:identifier>\r\n  <version>{}</version>\r\n  <keywords>{}</keywords>\r\n</coreProperties>",
        xml_text(&p.authors),
        xml_text(&p.description),
        xml_text(&p.id),
        p.ver.norm(),
        xml_text(&p.tags.join(" "))
    );
    let part = out.with_extension("nupkg.partial");
    let done = (|| {
        let mut w = Writer::new(File::create(&part)?);
        let now = zip::dos_time(&DateTime::now());
        let e = |n: String, time: u32| Entry { name: n, time, ..Default::default() };
        let text = |w: &mut Writer<File>, n: &str, t: String| w.add(e(n.into(), now), &mut t.as_bytes(), t.len() as u64, Level::Optimal, &mut || true);
        text(&mut w, "_rels/.rels", rels)?;
        text(&mut w, &encode(&spec_name), spec_text(p, empty))?;
        for (n, f) in files {
            let mut r = File::open(f)?;
            let m = r.metadata()?;
            let t = m.modified().map_or(now, |t| zip::dos_time(&DateTime::from_system(t).to_local()));
            w.add(e(encode(n), t), &mut r, m.len(), Level::Optimal, tick)?;
        }
        text(&mut w, "[Content_Types].xml", types)?;
        text(&mut w, &core[1..], props)?;
        w.finish()?.sync_all()
    })();
    if let Err(e) = done.and_then(|_| std::fs::rename(&part, out)) {
        let _ = std::fs::remove_file(&part);
        return Err(Error::new(e.kind(), format!("The package '{}' could not be written: {e}", out.display())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build(l: &[(&str, &str)]) -> Vec<u8> {
        let mut w = Writer::new(Cursor::new(vec![]));
        for (n, t) in l {
            w.add(Entry { name: n.to_string(), time: 0x5c9c_6000, ..Default::default() }, &mut t.as_bytes(), t.len() as u64, Level::Optimal, &mut || true).unwrap();
        }
        w.finish().unwrap().into_inner()
    }
    fn dir(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rsh-nupkg-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn content_stays_inside() {
        let d = dir("in");
        let t = d.join("a/target");
        for n in ["../x.ps1", "%2e%2e/x.ps1", "%2E%2E%2Fx.ps1", "..%5Cx.ps1", "/x.ps1", "sub/../../x.ps1"] {
            assert!(unpack(build(&[(n, "x")]), &t, &mut || true).is_err(), "{n}");
        }
        assert!(!d.join("x.ps1").exists() && !d.join("a/x.ps1").exists());
        unpack(build(&[("a%20b.ps1", "1"), ("_rels/.rels", ""), ("x.nuspec", ""), ("[Content_Types].xml", ""), ("package/y", ""), ("s/z.nuspec", "2")]), &t, &mut || true).unwrap();
        assert_eq!(tree(&t).unwrap().into_iter().map(|x| x.0).collect::<Vec<_>>(), ["a b.ps1", "s/z.nuspec"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn packages_survive_a_round_trip() {
        let d = dir("rt");
        std::fs::create_dir_all(d.join("M/sub")).unwrap();
        std::fs::write(d.join("M/M.psd1"), "@{}").unwrap();
        std::fs::write(d.join("M/sub/a b"), "x").unwrap();
        let p = Pkg {
            id: "M".into(),
            ver: Ver::parse("1.0-beta1").unwrap(),
            authors: "Me".into(),
            description: "A & <b>".into(),
            tags: vec!["PSModule".into(), "x".into()],
            deps: vec![Dep { name: "D".into(), range: Range::parse("1.0").unwrap() }, Dep { name: "E".into(), range: Range::parse("[2.0]").unwrap() }],
            ..Default::default()
        };
        let out = d.join("M.nupkg");
        pack(&out, &p, &tree(&d.join("M")).unwrap(), false, &mut || true).unwrap();
        let q = spec(&mut zip::open(&out.to_string_lossy()).unwrap()).unwrap().unwrap();
        assert_eq!((q.id.as_str(), q.ver.norm().as_str(), q.description.as_str(), q.kind), ("M", "1.0.0-beta1", "A & <b>", Kind::Module));
        assert_eq!(q.deps.iter().map(|d| d.range.to_string()).collect::<Vec<_>>(), ["[1.0.0, )", "[2.0.0, 2.0.0]"]);
        unpack(std::fs::read(&out).unwrap(), &d.join("back"), &mut || true).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("back/sub/a b")).unwrap(), "x");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
