//! A small reader and writer for DER structures.

/// One element: tag, content and total length.
#[derive(Clone, Copy)]
pub struct Tlv<'a> {
    pub tag: u8,
    pub body: &'a [u8],
    pub whole: &'a [u8],
}

pub fn read(b: &[u8]) -> Option<(Tlv<'_>, &[u8])> {
    let tag = *b.first()?;
    let l = *b.get(1)? as usize;
    let (len, head) = if l < 0x80 {
        (l, 2)
    } else {
        let n = l & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        (b.get(2..2 + n)?.iter().fold(0usize, |a, x| a << 8 | *x as usize), 2 + n)
    };
    let end = head.checked_add(len)?;
    Some((Tlv { tag, body: b.get(head..end)?, whole: &b[..end] }, &b[end..]))
}

pub fn items(mut b: &[u8]) -> Vec<Tlv<'_>> {
    let mut v = vec![];
    while let Some((t, r)) = read(b) {
        v.push(t);
        b = r;
    }
    v
}

impl<'a> Tlv<'a> {
    pub fn items(&self) -> Vec<Tlv<'a>> {
        items(self.body)
    }
    /// `1.2.840.113549`
    pub fn oid(&self) -> String {
        let (mut o, mut n, mut first) = (String::new(), 0u64, true);
        for b in self.body {
            n = n << 7 | (b & 0x7f) as u64;
            if b & 0x80 == 0 {
                if first {
                    let a = (n / 40).min(2);
                    o = format!("{a}.{}", n - a * 40);
                    first = false;
                } else {
                    o += &format!(".{n}");
                }
                n = 0;
            }
        }
        o
    }
    pub fn int(&self) -> i64 {
        self.body.iter().fold(0, |a, b| a << 8 | *b as i64)
    }
}

pub fn wrap(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut o = vec![tag];
    let n = body.len();
    if n < 0x80 {
        o.push(n as u8);
    } else {
        let b: Vec<u8> = n.to_be_bytes().into_iter().skip_while(|x| *x == 0).collect();
        o.push(0x80 | b.len() as u8);
        o.extend(b);
    }
    o.extend_from_slice(body);
    o
}
