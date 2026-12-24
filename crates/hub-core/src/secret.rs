//! Random credentials the Gateway generates (Orbit's `Str::random`).

use std::io::Read;

const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// `bytes` random bytes from the kernel's random source as lowercase hex: Orbit's database server admin password
/// (`hex::encode` of 24 random bytes), plain ASCII for every client and shell.
pub fn random_hex(bytes: usize) -> std::io::Result<String> {
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// `len` random letters and digits from the kernel's random source.
pub fn random(len: usize) -> std::io::Result<String> {
    let mut out = String::with_capacity(len);
    let mut file = std::fs::File::open("/dev/urandom")?;
    let mut buf = [0u8; 64];
    while out.len() < len {
        file.read_exact(&mut buf)?;
        // 248 is the largest multiple of 62 below 256, so every character is equally likely.
        for b in buf.iter().filter(|b| **b < 248) {
            if out.len() == len {
                break;
            }
            out.push(ALPHABET[(*b % 62) as usize] as char);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_strings_have_the_length_and_alphabet() {
        let a = random(40).unwrap();
        assert_eq!(a.len(), 40);
        assert!(a.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(a, random(40).unwrap());
    }
}
