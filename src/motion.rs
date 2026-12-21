//! Additional framing on negotiated routes only. The first section is an
//! unchanged, independently decodable V2 value. Old endpoints never see a frame.
mod recipe;
use std::collections::BTreeMap;
use uuid::Uuid;

pub const MAX_RECIPE: usize = 65536;
pub const MANIFEST_LIMIT: usize = 1024 * 1024;
pub const DELTA_LIMIT: usize = 8 * 1024 * 1024;
pub const CATALOGUE_PLAN: &str = "/composition_v2/catalogue/2/plan";
pub const CATALOGUE_COMMIT: &str = "/composition_v2/catalogue/2/commit";
pub const DIRECT: &str = "/composition_v2/confirmation/2";
pub const DELTA: &str = "/composition_v2/delta/2";
pub const PLAN_TAG: [u8; 5] = *b"FCAT\x02";
const MAGIC: [u8; 4] = *b"FMO\x01";
const MAX_ROWS: usize = 4096;
const ROW_HEADER: usize = 16 + 8 + 8 + 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Extension {
    pub document_revision: u64,
    pub edit_revision: u64,
    pub recipe: Vec<u8>,
}
pub type Extensions = BTreeMap<Uuid, Extension>;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Channel {
    Catalogue = 1,
    Direct = 2,
    Delta = 3,
}

impl Channel {
    fn limit(self) -> usize {
        match self {
            Self::Delta => DELTA_LIMIT,
            _ => MANIFEST_LIMIT,
        }
    }

    fn count(self, n: usize) -> Result<()> {
        if n > MAX_ROWS || (self == Self::Catalogue && n != 1) || (self == Self::Direct && n > 1) {
            return Err("invalid motion section count");
        }
        Ok(())
    }

    pub fn encode(self, base: &[u8], rows: &Extensions) -> Result<Vec<u8>> {
        self.count(rows.len())?;
        if base.is_empty() || base.len() > self.limit() - 11 {
            return Err("invalid base length");
        }
        let mut out = Vec::with_capacity(base.len() + 11);
        out.extend_from_slice(&MAGIC);
        out.push(self as u8);
        out.extend_from_slice(&(base.len() as u32).to_be_bytes());
        out.extend_from_slice(base);
        out.extend_from_slice(&(rows.len() as u16).to_be_bytes());
        for (id, row) in rows {
            row.check_header(*id)?;
            if out.len() + ROW_HEADER + row.recipe.len() > self.limit() {
                return Err("motion frame too large");
            }
            out.extend_from_slice(id.as_bytes());
            out.extend_from_slice(&row.document_revision.to_be_bytes());
            out.extend_from_slice(&row.edit_revision.to_be_bytes());
            out.extend_from_slice(&(row.recipe.len() as u32).to_be_bytes());
            out.extend_from_slice(&row.recipe);
        }
        Ok(out)
    }

    /// Check all lengths before copying. Decoding framing alone never grants
    /// permission to play a program. Future bytes can travel with a valid base.
    pub fn decode(self, mut data: &[u8]) -> Result<(&[u8], Extensions)> {
        if data.len() > self.limit()
            || take(&mut data, 4)? != MAGIC
            || take(&mut data, 1)? != [self as u8]
        {
            return Err("incompatible motion frame");
        }
        let len = u32::from_be_bytes(array(&mut data)?) as usize;
        if len == 0 {
            return Err("missing base");
        }
        let base = take(&mut data, len)?;
        let n = u16::from_be_bytes(array(&mut data)?) as usize;
        self.count(n)?;
        let mut rows = Extensions::new();
        for _ in 0..n {
            let id = Uuid::from_bytes(array(&mut data)?);
            if rows.last_key_value().is_some_and(|(last, _)| *last >= id) {
                return Err("duplicate or unordered motion id");
            }
            let document_revision = u64::from_be_bytes(array(&mut data)?);
            let edit_revision = u64::from_be_bytes(array(&mut data)?);
            let size = u32::from_be_bytes(array(&mut data)?) as usize;
            if !(1..=MAX_RECIPE).contains(&size) {
                return Err("invalid recipe length");
            }
            let row = Extension {
                document_revision,
                edit_revision,
                recipe: take(&mut data, size)?.to_vec(),
            };
            row.check_header(id)?;
            rows.insert(id, row);
        }
        if !data.is_empty() {
            return Err("trailing motion bytes");
        }
        Ok((base, rows))
    }
}

impl Extension {
    fn check_header(&self, id: Uuid) -> Result<()> {
        if id.is_nil()
            || self.document_revision > i64::MAX as u64
            || self.edit_revision > i64::MAX as u64
            || !(1..=MAX_RECIPE).contains(&self.recipe.len())
        {
            return Err("invalid motion header");
        }
        Ok(())
    }
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (front, remaining) = input.split_at_checked(n).ok_or("truncated motion frame")?;
    *input = remaining;
    Ok(front)
}

fn array<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    take(input, N)?
        .try_into()
        .map_err(|_| "invalid motion field")
}

#[cfg(test)]
mod tests;

/// Bound the graph separately from the opaque extension. The conversation
/// remains the authenticated context of the pending composition.
pub fn encode_direct(
    graph: &crate::CompositionDataV2,
    motion: Option<&Extension>,
) -> Result<Vec<u8>> {
    graph.validate().map_err(|_| "invalid direct composition")?;
    let mut rows = Extensions::new();
    if let Some(ext) = motion {
        ext.validate(graph)?;
        rows.insert(graph.composition_id(), ext.clone());
    }
    let base = bincode::encode_to_vec(graph, bincode::config::standard())
        .map_err(|_| "direct encoding failed")?;
    Channel::Direct.encode(&base, &rows)
}

pub fn decode_direct(input: &[u8]) -> Result<(crate::CompositionDataV2, Option<Extension>)> {
    let (base, rows) = Channel::Direct.decode(input)?;
    let (graph, read): (crate::CompositionDataV2, _) = bincode::decode_from_slice(
        base,
        bincode::config::standard().with_limit::<MANIFEST_LIMIT>(),
    )
    .map_err(|_| "invalid direct body")?;
    if read != base.len() {
        return Err("trailing direct bytes");
    }
    graph.validate().map_err(|_| "invalid direct composition")?;
    let ext = checked_extension(&graph, rows)?;
    Ok((graph, ext))
}

pub fn checked_extension(
    graph: &crate::CompositionDataV2,
    mut rows: Extensions,
) -> Result<Option<Extension>> {
    let ext = rows.remove(&graph.composition_id());
    if !rows.is_empty() {
        return Err("foreign motion binding");
    }
    if let Some(e) = &ext {
        e.validate(graph)?;
    }
    Ok(ext)
}
