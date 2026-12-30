use std::io::{Error, ErrorKind, Read, Result, Write};

use hyper::header::{HeaderName, HeaderValue};
use hyper::HeaderMap;

pub fn write_u8(writer: &mut impl Write, value: u8) -> Result<()>
{
    writer.write_all(&[value])
}

pub fn write_u16(writer: &mut impl Write, value: u16) -> Result<()>
{
    writer.write_all(&value.to_le_bytes())
}

pub fn write_u64(writer: &mut impl Write, value: u64) -> Result<()>
{
    writer.write_all(&value.to_le_bytes())
}

pub fn write_bytes(writer: &mut impl Write, bytes: &[u8]) -> Result<()>
{
    write_u64(writer, bytes.len() as u64)?;
    writer.write_all(bytes)
}

pub fn write_headers(writer: &mut impl Write, headers: &HeaderMap) -> Result<()>
{
    write_u64(writer, headers.len() as u64)?;
    for (name, value) in headers.iter() {
        write_bytes(writer, name.as_str().as_bytes())?;
        write_bytes(writer, value.as_bytes())?;
    }
    Ok(())
}

pub fn read_u8(reader: &mut impl Read) -> Result<u8>
{
    let mut buffer = [0u8; 1];
    reader.read_exact(&mut buffer)?;
    Ok(buffer[0])
}

pub fn read_u16(reader: &mut impl Read) -> Result<u16>
{
    let mut buffer = [0u8; 2];
    reader.read_exact(&mut buffer)?;
    Ok(u16::from_le_bytes(buffer))
}

pub fn read_u64(reader: &mut impl Read) -> Result<u64>
{
    let mut buffer = [0u8; 8];
    reader.read_exact(&mut buffer)?;
    Ok(u64::from_le_bytes(buffer))
}

/// Reads a length-prefixed byte array without trusting the length for the allocation.
pub fn read_bytes(reader: &mut impl Read) -> Result<Vec<u8>>
{
    let length = read_u64(reader)?;
    let mut bytes = Vec::new();
    reader.take(length).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != length {
        return Err(Error::new(ErrorKind::UnexpectedEof, "Truncated byte array"));
    }
    Ok(bytes)
}

pub fn read_headers(reader: &mut impl Read) -> Result<HeaderMap>
{
    let count = read_u64(reader)?;
    let mut headers = HeaderMap::new();
    for _ in 0..count {
        let name = HeaderName::from_bytes(&read_bytes(reader)?).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        let value = HeaderValue::from_bytes(&read_bytes(reader)?).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        headers.append(name, value);
    }
    Ok(headers)
}
