//! Verify Adapack payload checksums without extracting files.
use adaptive_compression::decompress_stream;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(input: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn verify(path: &str) -> io::Result<(u64, u64)> {
    let mut input = File::open(path)?;
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic != b"ACDIR001" {
        return Err(invalid("invalid archive signature"));
    }
    let mut files = 0;
    let mut bytes = 0u64;
    loop {
        let mut tag = [0];
        input.read_exact(&mut tag)?;
        if tag[0] == 0 {
            if input.stream_position()? != input.metadata()?.len() {
                return Err(invalid("trailing archive data"));
            }
            return Ok((files, bytes));
        }
        if tag[0] != 1 && tag[0] != 2 {
            return Err(invalid("invalid entry tag"));
        }
        let length = read_u32(&mut input)? as usize;
        if length == 0 || length > 65_535 {
            return Err(invalid("invalid path length"));
        }
        let mut name = vec![0; length];
        input.read_exact(&mut name)?;
        let name = String::from_utf8(name).map_err(|_| invalid("invalid UTF-8 path"))?;
        if name
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".." || p.contains(['\\', ':', '\0']))
        {
            return Err(invalid("invalid archive path"));
        }
        if read_u32(&mut input)? & !0o777 != 0 {
            return Err(invalid("invalid permissions"));
        }
        if tag[0] == 2 {
            let size = read_u64(&mut input)?;
            let compressed = read_u64(&mut input)?;
            let end = input
                .stream_position()?
                .checked_add(compressed)
                .ok_or_else(|| invalid("entry overflow"))?;
            let mut limited = (&mut input).take(compressed);
            let stats = decompress_stream(&mut limited, io::sink(), 2)?;
            if stats.original_bytes != size || limited.limit() != 0 {
                return Err(invalid("file length mismatch"));
            }
            input.seek(SeekFrom::Start(end))?;
            files += 1;
            bytes = bytes
                .checked_add(size)
                .ok_or_else(|| invalid("size overflow"))?;
        }
    }
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("Usage: verify_apak ARCHIVE");
        std::process::exit(2);
    });
    match verify(&path) {
        Ok((files, bytes)) => println!("Verified {files} files, {bytes} bytes"),
        Err(error) => {
            eprintln!("Verification failed: {error}");
            std::process::exit(1);
        }
    }
}
