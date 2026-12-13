use anyhow::{anyhow, bail, Result};
use std::borrow::Cow;

pub const CLASSFILE_MAGIC: u32 = 0xCAFE_BABE;
pub const MIN_MAJOR_VERSION: u16 = 45;
/// Latest JDK classfile major version verified against the parser (Java 27 = 71).
/// `parse_class` tolerates any `major_version >= MIN_MAJOR_VERSION` so Java 26+ classfiles
/// continue to parse without requiring a constant bump on every JDK release.
pub const MAX_MAJOR_VERSION: u16 = 71;

pub const ACC_PUBLIC: u16 = 0x0001;
pub const ACC_PRIVATE: u16 = 0x0002;
pub const ACC_PROTECTED: u16 = 0x0004;
pub const ACC_STATIC: u16 = 0x0008;
pub const ACC_FINAL: u16 = 0x0010;
pub const ACC_SUPER: u16 = 0x0020;
pub const ACC_SYNCHRONIZED: u16 = 0x0020;
pub const ACC_VOLATILE: u16 = 0x0040;
pub const ACC_BRIDGE: u16 = 0x0040;
pub const ACC_TRANSIENT: u16 = 0x0080;
pub const ACC_VARARGS: u16 = 0x0080;
pub const ACC_NATIVE: u16 = 0x0100;
pub const ACC_INTERFACE: u16 = 0x0200;
pub const ACC_ABSTRACT: u16 = 0x0400;
pub const ACC_STRICT: u16 = 0x0800;
pub const ACC_SYNTHETIC: u16 = 0x1000;
pub const ACC_ANNOTATION: u16 = 0x2000;
pub const ACC_ENUM: u16 = 0x4000;
pub const ACC_MODULE: u16 = 0x8000;

const CP_UTF8: u8 = 1;
const CP_INTEGER: u8 = 3;
const CP_FLOAT: u8 = 4;
const CP_LONG: u8 = 5;
const CP_DOUBLE: u8 = 6;
const CP_CLASS: u8 = 7;
const CP_STRING: u8 = 8;
const CP_FIELDREF: u8 = 9;
const CP_METHODREF: u8 = 10;
const CP_INTERFACE_METHODREF: u8 = 11;
const CP_NAME_AND_TYPE: u8 = 12;
const CP_METHOD_HANDLE: u8 = 15;
const CP_METHOD_TYPE: u8 = 16;
const CP_DYNAMIC: u8 = 17;
const CP_INVOKE_DYNAMIC: u8 = 18;
const CP_MODULE: u8 = 19;
const CP_PACKAGE: u8 = 20;

const MAX_ANNOTATION_DEPTH: usize = 64;

/// 8-byte constant-pool index slot over `&'a [u8]`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpSlot {
    pub tag: u8,
    pub offset: u32,
    pub len: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConstantPool<'a> {
    data: &'a [u8],
    slots: Vec<CpSlot>,
}

impl<'a> ConstantPool<'a> {
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn slot(&self, idx: u16) -> Option<CpSlot> {
        self.slots.get(idx as usize).copied().filter(|s| s.tag != 0)
    }

    fn require_slot(&self, idx: u16, expected_tag: u8, kind: &str) -> Result<CpSlot> {
        let slot = self
            .slot(idx)
            .ok_or_else(|| anyhow!("invalid constant pool index {idx} (expected {kind})"))?;
        if slot.tag != expected_tag {
            bail!(
                "constant pool entry {idx} has tag {} (expected {kind} tag {expected_tag})",
                slot.tag
            );
        }
        Ok(slot)
    }

    fn slot_slice(&self, slot: CpSlot) -> Result<&'a [u8]> {
        let start = slot.offset as usize;
        let end = start + slot.len as usize;
        self.data
            .get(start..end)
            .ok_or_else(|| anyhow!("constant pool payload out of bounds ({start}..{end})"))
    }

    pub fn utf8_bytes(&self, idx: u16) -> Result<&'a [u8]> {
        let slot = self.require_slot(idx, CP_UTF8, "Utf8")?;
        self.slot_slice(slot)
    }

    pub fn utf8(&self, idx: u16) -> Result<Cow<'a, str>> {
        let raw = self.utf8_bytes(idx)?;
        Ok(decode_mutf8(raw))
    }

    pub fn class_name(&self, idx: u16) -> Result<Cow<'a, str>> {
        let slot = self.require_slot(idx, CP_CLASS, "Class")?;
        let slice = self.slot_slice(slot)?;
        let name_idx = read_u16_at(slice, 0)?;
        self.utf8(name_idx)
    }

    pub fn name_and_type(&self, idx: u16) -> Result<(Cow<'a, str>, Cow<'a, str>)> {
        let slot = self.require_slot(idx, CP_NAME_AND_TYPE, "NameAndType")?;
        let slice = self.slot_slice(slot)?;
        let name_idx = read_u16_at(slice, 0)?;
        let desc_idx = read_u16_at(slice, 2)?;
        Ok((self.utf8(name_idx)?, self.utf8(desc_idx)?))
    }

    pub fn member_ref(&self, idx: u16) -> Result<MemberRef<'a>> {
        let slot = self
            .slot(idx)
            .ok_or_else(|| anyhow!("invalid constant pool index {idx} (expected MemberRef)"))?;
        if !matches!(slot.tag, CP_FIELDREF | CP_METHODREF | CP_INTERFACE_METHODREF) {
            bail!(
                "constant pool entry {idx} has tag {} (expected Fieldref/Methodref/InterfaceMethodref)",
                slot.tag
            );
        }
        let slice = self.slot_slice(slot)?;
        let class_idx = read_u16_at(slice, 0)?;
        let nat_idx = read_u16_at(slice, 2)?;
        let owner = self.class_name(class_idx)?;
        let (name, descriptor) = self.name_and_type(nat_idx)?;
        Ok(MemberRef {
            tag: slot.tag,
            owner,
            name,
            descriptor,
        })
    }

    pub fn method_handle(&self, idx: u16) -> Result<MethodHandleInfo<'a>> {
        let slot = self.require_slot(idx, CP_METHOD_HANDLE, "MethodHandle")?;
        let slice = self.slot_slice(slot)?;
        if slice.len() < 3 {
            bail!("truncated MethodHandle entry at constant pool index {idx}");
        }
        let ref_kind = slice[0];
        if !(1..=9).contains(&ref_kind) {
            bail!("invalid MethodHandle reference_kind {ref_kind} at constant pool index {idx}");
        }
        let ref_index = read_u16_at(slice, 1)?;
        let target = self.member_ref(ref_index).ok();
        Ok(MethodHandleInfo {
            ref_kind,
            ref_index,
            target,
        })
    }

    pub fn method_type(&self, idx: u16) -> Result<Cow<'a, str>> {
        let slot = self.require_slot(idx, CP_METHOD_TYPE, "MethodType")?;
        let slice = self.slot_slice(slot)?;
        let desc_idx = read_u16_at(slice, 0)?;
        self.utf8(desc_idx)
    }

    pub fn invoke_dynamic(&self, idx: u16) -> Result<InvokeDynamicInfo<'a>> {
        let slot = self
            .slot(idx)
            .ok_or_else(|| anyhow!("invalid constant pool index {idx} (expected Dynamic/InvokeDynamic)"))?;
        if !matches!(slot.tag, CP_DYNAMIC | CP_INVOKE_DYNAMIC) {
            bail!(
                "constant pool entry {idx} has tag {} (expected Dynamic/InvokeDynamic)",
                slot.tag
            );
        }
        let slice = self.slot_slice(slot)?;
        let bsm_idx = read_u16_at(slice, 0)?;
        let nat_idx = read_u16_at(slice, 2)?;
        let (name, descriptor) = self.name_and_type(nat_idx)?;
        Ok(InvokeDynamicInfo {
            bootstrap_method_attr_index: bsm_idx,
            name,
            descriptor,
        })
    }

    pub fn string_const(&self, idx: u16) -> Result<Cow<'a, str>> {
        let slot = self.require_slot(idx, CP_STRING, "String")?;
        let slice = self.slot_slice(slot)?;
        let str_idx = read_u16_at(slice, 0)?;
        self.utf8(str_idx)
    }

    pub fn integer_const(&self, idx: u16) -> Result<i32> {
        let slot = self.require_slot(idx, CP_INTEGER, "Integer")?;
        let slice = self.slot_slice(slot)?;
        let bytes: [u8; 4] = slice
            .get(0..4)
            .ok_or_else(|| anyhow!("truncated Integer constant at {idx}"))?
            .try_into()?;
        Ok(i32::from_be_bytes(bytes))
    }

    pub fn long_const(&self, idx: u16) -> Result<i64> {
        let slot = self.require_slot(idx, CP_LONG, "Long")?;
        let slice = self.slot_slice(slot)?;
        let bytes: [u8; 8] = slice
            .get(0..8)
            .ok_or_else(|| anyhow!("truncated Long constant at {idx}"))?
            .try_into()?;
        Ok(i64::from_be_bytes(bytes))
    }

    pub fn float_const(&self, idx: u16) -> Result<f32> {
        let slot = self.require_slot(idx, CP_FLOAT, "Float")?;
        let slice = self.slot_slice(slot)?;
        let bytes: [u8; 4] = slice
            .get(0..4)
            .ok_or_else(|| anyhow!("truncated Float constant at {idx}"))?
            .try_into()?;
        Ok(f32::from_be_bytes(bytes))
    }

    pub fn double_const(&self, idx: u16) -> Result<f64> {
        let slot = self.require_slot(idx, CP_DOUBLE, "Double")?;
        let slice = self.slot_slice(slot)?;
        let bytes: [u8; 8] = slice
            .get(0..8)
            .ok_or_else(|| anyhow!("truncated Double constant at {idx}"))?
            .try_into()?;
        Ok(f64::from_be_bytes(bytes))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberRef<'a> {
    pub tag: u8,
    pub owner: Cow<'a, str>,
    pub name: Cow<'a, str>,
    pub descriptor: Cow<'a, str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodHandleInfo<'a> {
    pub ref_kind: u8,
    pub ref_index: u16,
    pub target: Option<MemberRef<'a>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvokeDynamicInfo<'a> {
    pub bootstrap_method_attr_index: u16,
    pub name: Cow<'a, str>,
    pub descriptor: Cow<'a, str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BootstrapMethod {
    pub method_ref: u16,
    pub arguments: Vec<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LambdaTarget {
    pub bsm_index: u16,
    pub impl_ref_kind: u8,
    pub impl_owner: String,
    pub impl_name: String,
    pub impl_descriptor: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnnotationInfo {
    pub descriptor: String,
    pub visible: bool,
    pub elements: Vec<(String, String)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExceptionHandler {
    pub start_pc: u16,
    pub end_pc: u16,
    pub handler_pc: u16,
    pub catch_type: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LineNumberEntry {
    pub start_pc: u16,
    pub line_number: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalVariableEntry {
    pub start_pc: u16,
    pub length: u16,
    pub name: String,
    pub descriptor: String,
    pub index: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operand {
    None,
    Byte(i8),
    UByte(u8),
    Short(i16),
    CpIndex(u16),
    Local(u16),
    Iinc { index: u16, delta: i16 },
    Branch(i32),
    InvokeInterface { cp_index: u16, count: u8 },
    InvokeDynamic { cp_index: u16 },
    NewArray(u8),
    MultiANewArray { cp_index: u16, dimensions: u8 },
    TableSwitch { default_offset: i32, low: i32, high: i32, offsets: Vec<i32> },
    LookupSwitch { default_offset: i32, pairs: Vec<(i32, i32)> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Instruction {
    pub bci: u32,
    pub opcode: u8,
    pub len: u16,
    pub wide: bool,
    pub operand: Operand,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodeView<'a> {
    pub max_stack: u16,
    pub max_locals: u16,
    pub code: &'a [u8],
    pub exception_table: Vec<ExceptionHandler>,
    pub line_numbers: Vec<LineNumberEntry>,
    pub local_variables: Vec<LocalVariableEntry>,
}

impl<'a> CodeView<'a> {
    pub fn decode_instructions(&self) -> Result<Vec<Instruction>> {
        decode_bytecode(self.code)
    }

    pub fn line_for_bci(&self, bci: u32) -> Option<u16> {
        let mut best: Option<(u16, u16)> = None;
        for entry in &self.line_numbers {
            if u32::from(entry.start_pc) <= bci {
                match best {
                    None => best = Some((entry.start_pc, entry.line_number)),
                    Some((best_pc, _)) if entry.start_pc >= best_pc => {
                        best = Some((entry.start_pc, entry.line_number));
                    }
                    _ => {}
                }
            }
        }
        best.map(|(_, line)| line)
    }

    pub fn bcis_for_line(&self, line: u16) -> Vec<u32> {
        self.line_numbers
            .iter()
            .filter(|e| e.line_number == line)
            .map(|e| u32::from(e.start_pc))
            .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldView<'a> {
    pub access_flags: u16,
    pub name: Cow<'a, str>,
    pub descriptor: Cow<'a, str>,
    pub annotations: Vec<AnnotationInfo>,
    pub constant_value_index: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodView<'a> {
    pub access_flags: u16,
    pub name: Cow<'a, str>,
    pub descriptor: Cow<'a, str>,
    pub code: Option<CodeView<'a>>,
    pub annotations: Vec<AnnotationInfo>,
    pub declared_exceptions: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordComponentView<'a> {
    pub name: Cow<'a, str>,
    pub descriptor: Cow<'a, str>,
    pub annotations: Vec<AnnotationInfo>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClassView<'a> {
    pub minor_version: u16,
    pub major_version: u16,
    pub cp: ConstantPool<'a>,
    pub access_flags: u16,
    pub this_class: Cow<'a, str>,
    pub super_class: Option<Cow<'a, str>>,
    pub interfaces: Vec<Cow<'a, str>>,
    pub fields: Vec<FieldView<'a>>,
    pub methods: Vec<MethodView<'a>>,
    pub source_file: Option<Cow<'a, str>>,
    pub bootstrap_methods: Vec<BootstrapMethod>,
    pub annotations: Vec<AnnotationInfo>,
    pub nest_host: Option<Cow<'a, str>>,
    pub nest_members: Vec<Cow<'a, str>>,
    pub record_components: Vec<RecordComponentView<'a>>,
    pub permitted_subclasses: Vec<Cow<'a, str>>,
}

impl<'a> ClassView<'a> {
    pub fn resolve_lambda_target(&self, bsm_index: u16) -> Option<LambdaTarget> {
        let bsm = self.bootstrap_methods.get(bsm_index as usize)?;
        let bsm_mh = self.cp.method_handle(bsm.method_ref).ok()?;
        let bsm_target = bsm_mh.target?;
        if bsm_target.owner != "java/lang/invoke/LambdaMetafactory"
            || (bsm_target.name != "metafactory" && bsm_target.name != "altMetafactory")
        {
            return None;
        }
        let impl_mh_idx = *bsm.arguments.get(1)?;
        let impl_mh = self.cp.method_handle(impl_mh_idx).ok()?;
        let impl_target = impl_mh.target?;
        Some(LambdaTarget {
            bsm_index,
            impl_ref_kind: impl_mh.ref_kind,
            impl_owner: impl_target.owner.into_owned(),
            impl_name: impl_target.name.into_owned(),
            impl_descriptor: impl_target.descriptor.into_owned(),
        })
    }

    pub fn resolve_invokedynamic_target(&self, cp_index: u16) -> Option<LambdaTarget> {
        let indy = self.cp.invoke_dynamic(cp_index).ok()?;
        self.resolve_lambda_target(indy.bootstrap_method_attr_index)
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| anyhow!("unexpected EOF at offset {}", self.pos))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u16(&mut self) -> Result<u16> {
        let bytes: [u8; 2] = self
            .data
            .get(self.pos..self.pos + 2)
            .ok_or_else(|| anyhow!("unexpected EOF reading u16 at offset {}", self.pos))?
            .try_into()?;
        self.pos += 2;
        Ok(u16::from_be_bytes(bytes))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let bytes: [u8; 4] = self
            .data
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| anyhow!("unexpected EOF reading u32 at offset {}", self.pos))?
            .try_into()?;
        self.pos += 4;
        Ok(u32::from_be_bytes(bytes))
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow!("slice length overflow at offset {}", self.pos))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| anyhow!("unexpected EOF reading {len} bytes at offset {}", self.pos))?;
        self.pos = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<()> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow!("skip length overflow at offset {}", self.pos))?;
        if end > self.data.len() {
            bail!("unexpected EOF skipping {len} bytes at offset {}", self.pos);
        }
        self.pos = end;
        Ok(())
    }
}

fn read_u16_at(slice: &[u8], offset: usize) -> Result<u16> {
    let bytes: [u8; 2] = slice
        .get(offset..offset + 2)
        .ok_or_else(|| anyhow!("truncated u16 at offset {offset}"))?
        .try_into()?;
    Ok(u16::from_be_bytes(bytes))
}

/// Decode JVMS Modified UTF-8 (MUTF-8) zero-copy when valid UTF-8, otherwise allocating.
fn decode_mutf8<'a>(raw: &'a [u8]) -> Cow<'a, str> {
    if let Ok(s) = std::str::from_utf8(raw) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b0 = raw[i];
        if b0 < 0x80 {
            out.push(b0 as char);
            i += 1;
        } else if (b0 & 0xE0) == 0xC0 {
            if i + 1 < raw.len() {
                let b1 = raw[i + 1];
                if (b1 & 0xC0) == 0x80 {
                    let cp = ((u32::from(b0 & 0x1F)) << 6) | u32::from(b1 & 0x3F);
                    // MUTF-8 encodes U+0000 as 0xC0 0x80.
                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                    i += 2;
                    continue;
                }
            }
            out.push('\u{FFFD}');
            i += 1;
        } else if (b0 & 0xF0) == 0xE0 {
            if i + 2 < raw.len() {
                let b1 = raw[i + 1];
                let b2 = raw[i + 2];
                if (b1 & 0xC0) == 0x80 && (b2 & 0xC0) == 0x80 {
                    let unit = ((u32::from(b0 & 0x0F)) << 12)
                        | ((u32::from(b1 & 0x3F)) << 6)
                        | u32::from(b2 & 0x3F);
                    // Check for supplementary surrogate pair encoded as two 3-byte sequences.
                    if (0xD800..=0xDBFF).contains(&unit) && i + 5 < raw.len() {
                        let b3 = raw[i + 3];
                        let b4 = raw[i + 4];
                        let b5 = raw[i + 5];
                        if (b3 & 0xF0) == 0xE0 && (b4 & 0xC0) == 0x80 && (b5 & 0xC0) == 0x80 {
                            let low = ((u32::from(b3 & 0x0F)) << 12)
                                | ((u32::from(b4 & 0x3F)) << 6)
                                | u32::from(b5 & 0x3F);
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let cp = 0x1_0000 + (((unit - 0xD800) << 10) | (low - 0xDC00));
                                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                i += 6;
                                continue;
                            }
                        }
                    }
                    out.push(char::from_u32(unit).unwrap_or('\u{FFFD}'));
                    i += 3;
                    continue;
                }
            }
            out.push('\u{FFFD}');
            i += 1;
        } else {
            out.push('\u{FFFD}');
            i += 1;
        }
    }
    Cow::Owned(out)
}

fn parse_constant_pool<'a>(reader: &mut Reader<'a>, bytes: &'a [u8]) -> Result<ConstantPool<'a>> {
    let cp_count = reader.read_u16()? as usize;
    if cp_count == 0 {
        bail!("invalid constant_pool_count 0");
    }
    let mut slots = Vec::with_capacity(cp_count);
    slots.push(CpSlot {
        tag: 0,
        offset: 0,
        len: 0,
    });

    let mut idx = 1usize;
    while idx < cp_count {
        let tag = reader.read_u8()?;
        let (payload_offset, payload_len, two_slots) = match tag {
            CP_UTF8 => {
                let len = reader.read_u16()?;
                let off = u32::try_from(reader.pos)
                    .map_err(|_| anyhow!("classfile exceeds 4 GiB offset limit"))?;
                reader.skip(len as usize)?;
                (off, len, false)
            }
            CP_INTEGER | CP_FLOAT | CP_FIELDREF | CP_METHODREF | CP_INTERFACE_METHODREF
            | CP_NAME_AND_TYPE | CP_DYNAMIC | CP_INVOKE_DYNAMIC => {
                let off = u32::try_from(reader.pos)
                    .map_err(|_| anyhow!("classfile exceeds 4 GiB offset limit"))?;
                reader.skip(4)?;
                (off, 4, false)
            }
            CP_LONG | CP_DOUBLE => {
                let off = u32::try_from(reader.pos)
                    .map_err(|_| anyhow!("classfile exceeds 4 GiB offset limit"))?;
                reader.skip(8)?;
                (off, 8, true)
            }
            CP_CLASS | CP_STRING | CP_METHOD_TYPE | CP_MODULE | CP_PACKAGE => {
                let off = u32::try_from(reader.pos)
                    .map_err(|_| anyhow!("classfile exceeds 4 GiB offset limit"))?;
                reader.skip(2)?;
                (off, 2, false)
            }
            CP_METHOD_HANDLE => {
                let off = u32::try_from(reader.pos)
                    .map_err(|_| anyhow!("classfile exceeds 4 GiB offset limit"))?;
                reader.skip(3)?;
                (off, 3, false)
            }
            _ => bail!("unknown constant pool tag {tag} at index {idx}"),
        };

        slots.push(CpSlot {
            tag,
            offset: payload_offset,
            len: payload_len,
        });
        idx += 1;

        if two_slots {
            if idx >= cp_count {
                bail!("Long/Double at constant pool index {} overflows constant_pool_count {cp_count}", idx - 1);
            }
            slots.push(CpSlot {
                tag: 0,
                offset: 0,
                len: 0,
            });
            idx += 1;
        }
    }

    Ok(ConstantPool { data: bytes, slots })
}

fn parse_element_value(
    reader: &mut Reader<'_>,
    cp: &ConstantPool<'_>,
    depth: usize,
) -> Result<String> {
    if depth > MAX_ANNOTATION_DEPTH {
        bail!("annotation nesting depth exceeds {MAX_ANNOTATION_DEPTH}");
    }
    let tag = reader.read_u8()?;
    match tag {
        b'B' | b'I' | b'S' => {
            let idx = reader.read_u16()?;
            Ok(cp.integer_const(idx)?.to_string())
        }
        b'C' => {
            let idx = reader.read_u16()?;
            let v = cp.integer_const(idx)?;
            if let Some(ch) = char::from_u32(v as u32) {
                Ok(ch.to_string())
            } else {
                Ok(v.to_string())
            }
        }
        b'Z' => {
            let idx = reader.read_u16()?;
            let v = cp.integer_const(idx)?;
            Ok(if v != 0 { "true" } else { "false" }.to_string())
        }
        b'J' => {
            let idx = reader.read_u16()?;
            Ok(cp.long_const(idx)?.to_string())
        }
        b'F' => {
            let idx = reader.read_u16()?;
            Ok(cp.float_const(idx)?.to_string())
        }
        b'D' => {
            let idx = reader.read_u16()?;
            Ok(cp.double_const(idx)?.to_string())
        }
        b's' => {
            let idx = reader.read_u16()?;
            Ok(cp.utf8(idx)?.into_owned())
        }
        b'e' => {
            let type_name_idx = reader.read_u16()?;
            let const_name_idx = reader.read_u16()?;
            let ty = cp.utf8(type_name_idx)?;
            let name = cp.utf8(const_name_idx)?;
            Ok(format!("{ty}.{name}"))
        }
        b'c' => {
            let class_info_idx = reader.read_u16()?;
            Ok(cp.utf8(class_info_idx)?.into_owned())
        }
        b'@' => {
            let nested = parse_annotation(reader, cp, true, depth + 1)?;
            if nested.elements.is_empty() {
                Ok(format!("@{}", nested.descriptor))
            } else {
                let pairs: Vec<String> = nested
                    .elements
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                Ok(format!("@{}({})", nested.descriptor, pairs.join(", ")))
            }
        }
        b'[' => {
            let num_values = reader.read_u16()?;
            let mut items = Vec::with_capacity(num_values as usize);
            for _ in 0..num_values {
                items.push(parse_element_value(reader, cp, depth + 1)?);
            }
            Ok(format!("[{}]", items.join(", ")))
        }
        _ => bail!("unknown annotation element_value tag '{tag}' ({})", tag as char),
    }
}

fn parse_annotation(
    reader: &mut Reader<'_>,
    cp: &ConstantPool<'_>,
    visible: bool,
    depth: usize,
) -> Result<AnnotationInfo> {
    let type_idx = reader.read_u16()?;
    let descriptor = cp.utf8(type_idx)?.into_owned();
    let num_pairs = reader.read_u16()?;
    let mut elements = Vec::with_capacity(num_pairs as usize);
    for _ in 0..num_pairs {
        let name_idx = reader.read_u16()?;
        let elem_name = cp.utf8(name_idx)?.into_owned();
        let val = parse_element_value(reader, cp, depth)?;
        elements.push((elem_name, val));
    }
    Ok(AnnotationInfo {
        descriptor,
        visible,
        elements,
    })
}

fn parse_annotations_attr(
    payload: &[u8],
    cp: &ConstantPool<'_>,
    visible: bool,
) -> Result<Vec<AnnotationInfo>> {
    let mut reader = Reader::new(payload);
    let num_annotations = reader.read_u16()?;
    let mut out = Vec::with_capacity(num_annotations as usize);
    for _ in 0..num_annotations {
        out.push(parse_annotation(&mut reader, cp, visible, 0)?);
    }
    Ok(out)
}

fn parse_code_attribute<'a>(payload: &'a [u8], cp: &ConstantPool<'a>) -> Result<CodeView<'a>> {
    let mut reader = Reader::new(payload);
    let max_stack = reader.read_u16()?;
    let max_locals = reader.read_u16()?;
    let code_length = reader.read_u32()? as usize;
    let code = reader.read_slice(code_length)?;

    let exc_len = reader.read_u16()? as usize;
    let mut exception_table = Vec::with_capacity(exc_len);
    for _ in 0..exc_len {
        let start_pc = reader.read_u16()?;
        let end_pc = reader.read_u16()?;
        let handler_pc = reader.read_u16()?;
        let catch_type_idx = reader.read_u16()?;
        let catch_type = if catch_type_idx == 0 {
            None
        } else {
            Some(cp.class_name(catch_type_idx)?.into_owned())
        };
        exception_table.push(ExceptionHandler {
            start_pc,
            end_pc,
            handler_pc,
            catch_type,
        });
    }

    let mut line_numbers = Vec::new();
    let mut local_variables = Vec::new();

    let sub_attrs_count = reader.read_u16()?;
    for _ in 0..sub_attrs_count {
        let attr_name_idx = reader.read_u16()?;
        let attr_len = reader.read_u32()? as usize;
        let attr_payload = reader.read_slice(attr_len)?;
        let attr_name = cp.utf8(attr_name_idx)?;
        match attr_name.as_ref() {
            "LineNumberTable" => {
                let mut sub = Reader::new(attr_payload);
                let count = sub.read_u16()? as usize;
                line_numbers.reserve(count);
                for _ in 0..count {
                    let start_pc = sub.read_u16()?;
                    let line_number = sub.read_u16()?;
                    line_numbers.push(LineNumberEntry {
                        start_pc,
                        line_number,
                    });
                }
            }
            "LocalVariableTable" => {
                let mut sub = Reader::new(attr_payload);
                let count = sub.read_u16()? as usize;
                local_variables.reserve(count);
                for _ in 0..count {
                    let start_pc = sub.read_u16()?;
                    let length = sub.read_u16()?;
                    let name_idx = sub.read_u16()?;
                    let desc_idx = sub.read_u16()?;
                    let index = sub.read_u16()?;
                    local_variables.push(LocalVariableEntry {
                        start_pc,
                        length,
                        name: cp.utf8(name_idx)?.into_owned(),
                        descriptor: cp.utf8(desc_idx)?.into_owned(),
                        index,
                    });
                }
            }
            _ => {}
        }
    }

    Ok(CodeView {
        max_stack,
        max_locals,
        code,
        exception_table,
        line_numbers,
        local_variables,
    })
}

pub fn parse_class<'a>(bytes: &'a [u8]) -> Result<ClassView<'a>> {
    let mut reader = Reader::new(bytes);
    let magic = reader.read_u32()?;
    if magic != CLASSFILE_MAGIC {
        bail!("invalid classfile magic {magic:#010x} (expected {CLASSFILE_MAGIC:#010x})");
    }

    let minor_version = reader.read_u16()?;
    let major_version = reader.read_u16()?;
    if major_version < MIN_MAJOR_VERSION {
        bail!(
            "unsupported classfile major version {major_version} (minimum supported {MIN_MAJOR_VERSION})"
        );
    }

    let cp = parse_constant_pool(&mut reader, bytes)?;
    let access_flags = reader.read_u16()?;
    let this_class_idx = reader.read_u16()?;
    let super_class_idx = reader.read_u16()?;
    let this_class = cp.class_name(this_class_idx)?;
    let super_class = if super_class_idx == 0 {
        None
    } else {
        Some(cp.class_name(super_class_idx)?)
    };

    let interfaces_count = reader.read_u16()? as usize;
    let mut interfaces = Vec::with_capacity(interfaces_count);
    for _ in 0..interfaces_count {
        let iface_idx = reader.read_u16()?;
        interfaces.push(cp.class_name(iface_idx)?);
    }

    let fields_count = reader.read_u16()? as usize;
    let mut fields = Vec::with_capacity(fields_count);
    for _ in 0..fields_count {
        let f_access = reader.read_u16()?;
        let f_name_idx = reader.read_u16()?;
        let f_desc_idx = reader.read_u16()?;
        let f_attrs_count = reader.read_u16()?;

        let mut annotations = Vec::new();
        let mut constant_value_index = None;
        for _ in 0..f_attrs_count {
            let attr_name_idx = reader.read_u16()?;
            let attr_len = reader.read_u32()? as usize;
            let payload = reader.read_slice(attr_len)?;
            let attr_name = cp.utf8(attr_name_idx)?;
            match attr_name.as_ref() {
                "ConstantValue" => {
                    let mut sub = Reader::new(payload);
                    constant_value_index = Some(sub.read_u16()?);
                }
                "RuntimeVisibleAnnotations" => {
                    annotations.extend(parse_annotations_attr(payload, &cp, true)?);
                }
                "RuntimeInvisibleAnnotations" => {
                    annotations.extend(parse_annotations_attr(payload, &cp, false)?);
                }
                _ => {}
            }
        }

        fields.push(FieldView {
            access_flags: f_access,
            name: cp.utf8(f_name_idx)?,
            descriptor: cp.utf8(f_desc_idx)?,
            annotations,
            constant_value_index,
        });
    }

    let methods_count = reader.read_u16()? as usize;
    let mut methods = Vec::with_capacity(methods_count);
    for _ in 0..methods_count {
        let m_access = reader.read_u16()?;
        let m_name_idx = reader.read_u16()?;
        let m_desc_idx = reader.read_u16()?;
        let m_attrs_count = reader.read_u16()?;

        let mut code = None;
        let mut annotations = Vec::new();
        let mut declared_exceptions = Vec::new();
        for _ in 0..m_attrs_count {
            let attr_name_idx = reader.read_u16()?;
            let attr_len = reader.read_u32()? as usize;
            let payload = reader.read_slice(attr_len)?;
            let attr_name = cp.utf8(attr_name_idx)?;
            match attr_name.as_ref() {
                "Code" => {
                    code = Some(parse_code_attribute(payload, &cp)?);
                }
                "Exceptions" => {
                    let mut sub = Reader::new(payload);
                    let count = sub.read_u16()? as usize;
                    declared_exceptions.reserve(count);
                    for _ in 0..count {
                        let ex_idx = sub.read_u16()?;
                        declared_exceptions.push(cp.class_name(ex_idx)?.into_owned());
                    }
                }
                "RuntimeVisibleAnnotations" => {
                    annotations.extend(parse_annotations_attr(payload, &cp, true)?);
                }
                "RuntimeInvisibleAnnotations" => {
                    annotations.extend(parse_annotations_attr(payload, &cp, false)?);
                }
                _ => {}
            }
        }

        methods.push(MethodView {
            access_flags: m_access,
            name: cp.utf8(m_name_idx)?,
            descriptor: cp.utf8(m_desc_idx)?,
            code,
            annotations,
            declared_exceptions,
        });
    }

    let class_attrs_count = reader.read_u16()?;
    let mut source_file = None;
    let mut bootstrap_methods = Vec::new();
    let mut annotations = Vec::new();
    let mut nest_host = None;
    let mut nest_members = Vec::new();
    let mut record_components = Vec::new();
    let mut permitted_subclasses = Vec::new();
    for _ in 0..class_attrs_count {
        let attr_name_idx = reader.read_u16()?;
        let attr_len = reader.read_u32()? as usize;
        let payload = reader.read_slice(attr_len)?;
        let attr_name = cp.utf8(attr_name_idx)?;
        match attr_name.as_ref() {
            "SourceFile" => {
                let mut sub = Reader::new(payload);
                let idx = sub.read_u16()?;
                source_file = Some(cp.utf8(idx)?);
            }
            "BootstrapMethods" => {
                let mut sub = Reader::new(payload);
                let num_bsm = sub.read_u16()? as usize;
                bootstrap_methods.reserve(num_bsm);
                for _ in 0..num_bsm {
                    let method_ref = sub.read_u16()?;
                    let num_args = sub.read_u16()? as usize;
                    let mut arguments = Vec::with_capacity(num_args);
                    for _ in 0..num_args {
                        arguments.push(sub.read_u16()?);
                    }
                    bootstrap_methods.push(BootstrapMethod {
                        method_ref,
                        arguments,
                    });
                }
            }
            "RuntimeVisibleAnnotations" => {
                annotations.extend(parse_annotations_attr(payload, &cp, true)?);
            }
            "RuntimeInvisibleAnnotations" => {
                annotations.extend(parse_annotations_attr(payload, &cp, false)?);
            }
            "NestHost" => {
                let mut sub = Reader::new(payload);
                let host_idx = sub.read_u16()?;
                nest_host = Some(cp.class_name(host_idx)?);
            }
            "NestMembers" => {
                let mut sub = Reader::new(payload);
                let count = sub.read_u16()? as usize;
                nest_members.reserve(count);
                for _ in 0..count {
                    let cls_idx = sub.read_u16()?;
                    nest_members.push(cp.class_name(cls_idx)?);
                }
            }
            "PermittedSubclasses" => {
                let mut sub = Reader::new(payload);
                let count = sub.read_u16()? as usize;
                permitted_subclasses.reserve(count);
                for _ in 0..count {
                    let cls_idx = sub.read_u16()?;
                    permitted_subclasses.push(cp.class_name(cls_idx)?);
                }
            }
            "Record" => {
                let mut sub = Reader::new(payload);
                let components_count = sub.read_u16()? as usize;
                record_components.reserve(components_count);
                for _ in 0..components_count {
                    let name_idx = sub.read_u16()?;
                    let desc_idx = sub.read_u16()?;
                    let attrs_count = sub.read_u16()?;
                    let mut comp_annotations = Vec::new();
                    for _ in 0..attrs_count {
                        let c_attr_name_idx = sub.read_u16()?;
                        let c_attr_len = sub.read_u32()? as usize;
                        let c_payload = sub.read_slice(c_attr_len)?;
                        let c_attr_name = cp.utf8(c_attr_name_idx)?;
                        match c_attr_name.as_ref() {
                            "RuntimeVisibleAnnotations" => {
                                comp_annotations
                                    .extend(parse_annotations_attr(c_payload, &cp, true)?);
                            }
                            "RuntimeInvisibleAnnotations" => {
                                comp_annotations
                                    .extend(parse_annotations_attr(c_payload, &cp, false)?);
                            }
                            _ => {}
                        }
                    }
                    record_components.push(RecordComponentView {
                        name: cp.utf8(name_idx)?,
                        descriptor: cp.utf8(desc_idx)?,
                        annotations: comp_annotations,
                    });
                }
            }
            _ => {}
        }
    }

    Ok(ClassView {
        minor_version,
        major_version,
        cp,
        access_flags,
        this_class,
        super_class,
        interfaces,
        fields,
        methods,
        source_file,
        bootstrap_methods,
        annotations,
        nest_host,
        nest_members,
        record_components,
        permitted_subclasses,
    })
}

pub fn decode_bytecode(code: &[u8]) -> Result<Vec<Instruction>> {
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < code.len() {
        let bci = u32::try_from(pos).map_err(|_| anyhow!("bytecode exceeds 4 GiB"))?;
        let opcode = code[pos];
        pos += 1;

        match opcode {
            // 0-operand instructions
            0x00..=0x0F
            | 0x1A..=0x35
            | 0x3B..=0x83
            | 0x85..=0x98
            | 0xAC..=0xB1
            | 0xBE
            | 0xBF
            | 0xC2
            | 0xC3 => {
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 1,
                    wide: false,
                    operand: Operand::None,
                });
            }

            // bipush
            0x10 => {
                let val = *code
                    .get(pos)
                    .ok_or_else(|| anyhow!("truncated bipush at bci {bci}"))?
                    as i8;
                pos += 1;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 2,
                    wide: false,
                    operand: Operand::Byte(val),
                });
            }

            // sipush
            0x11 => {
                let val = read_i16_code(code, pos, bci, "sipush")?;
                pos += 2;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 3,
                    wide: false,
                    operand: Operand::Short(val),
                });
            }

            // ldc
            0x12 => {
                let idx = *code
                    .get(pos)
                    .ok_or_else(|| anyhow!("truncated ldc at bci {bci}"))?;
                pos += 1;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 2,
                    wide: false,
                    operand: Operand::CpIndex(u16::from(idx)),
                });
            }

            // ldc_w, ldc2_w, getstatic..invokestatic, new, anewarray, checkcast, instanceof
            0x13 | 0x14 | 0xB2..=0xB8 | 0xBB | 0xBD | 0xC0 | 0xC1 => {
                let idx = read_u16_code(code, pos, bci, opcode_mnemonic(opcode))?;
                pos += 2;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 3,
                    wide: false,
                    operand: Operand::CpIndex(idx),
                });
            }

            // iload..aload, istore..astore, ret
            0x15..=0x19 | 0x36..=0x3A | 0xA9 => {
                let idx = *code
                    .get(pos)
                    .ok_or_else(|| anyhow!("truncated {} at bci {bci}", opcode_mnemonic(opcode)))?;
                pos += 1;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 2,
                    wide: false,
                    operand: Operand::Local(u16::from(idx)),
                });
            }

            // iinc
            0x84 => {
                let idx = *code
                    .get(pos)
                    .ok_or_else(|| anyhow!("truncated iinc index at bci {bci}"))?;
                let delta = *code
                    .get(pos + 1)
                    .ok_or_else(|| anyhow!("truncated iinc const at bci {bci}"))?
                    as i8;
                pos += 2;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 3,
                    wide: false,
                    operand: Operand::Iinc {
                        index: u16::from(idx),
                        delta: i16::from(delta),
                    },
                });
            }

            // 16-bit branch instructions
            0x99..=0xA8 | 0xC6 | 0xC7 => {
                let offset = read_i16_code(code, pos, bci, opcode_mnemonic(opcode))?;
                pos += 2;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 3,
                    wide: false,
                    operand: Operand::Branch(i32::from(offset)),
                });
            }

            // tableswitch
            0xAA => {
                let pad = (4 - (pos % 4)) % 4;
                if pos + pad > code.len() {
                    bail!("truncated tableswitch padding at bci {bci}");
                }
                pos += pad;
                let default_offset = read_i32_code(code, pos, bci, "tableswitch default")?;
                let low = read_i32_code(code, pos + 4, bci, "tableswitch low")?;
                let high = read_i32_code(code, pos + 8, bci, "tableswitch high")?;
                pos += 12;
                if high < low {
                    bail!("invalid tableswitch range {low}..={high} at bci {bci}");
                }
                let count = i64::from(high) - i64::from(low) + 1;
                let byte_count = count
                    .checked_mul(4)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(|| anyhow!("tableswitch entry count overflow at bci {bci}"))?;
                if pos + byte_count > code.len() {
                    bail!("truncated tableswitch jump table at bci {bci}");
                }
                let mut offsets = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    offsets.push(read_i32_code(code, pos, bci, "tableswitch offset")?);
                    pos += 4;
                }
                let len = u16::try_from(pos - bci as usize)
                    .map_err(|_| anyhow!("tableswitch instruction length exceeds u16::MAX at bci {bci}"))?;
                out.push(Instruction {
                    bci,
                    opcode,
                    len,
                    wide: false,
                    operand: Operand::TableSwitch {
                        default_offset,
                        low,
                        high,
                        offsets,
                    },
                });
            }

            // lookupswitch
            0xAB => {
                let pad = (4 - (pos % 4)) % 4;
                if pos + pad > code.len() {
                    bail!("truncated lookupswitch padding at bci {bci}");
                }
                pos += pad;
                let default_offset = read_i32_code(code, pos, bci, "lookupswitch default")?;
                let npairs = read_i32_code(code, pos + 4, bci, "lookupswitch npairs")?;
                pos += 8;
                if npairs < 0 {
                    bail!("negative lookupswitch npairs {npairs} at bci {bci}");
                }
                let count = npairs as usize;
                let byte_count = count
                    .checked_mul(8)
                    .ok_or_else(|| anyhow!("lookupswitch byte count overflow at bci {bci}"))?;
                if pos + byte_count > code.len() {
                    bail!("truncated lookupswitch pairs at bci {bci}");
                }
                let mut pairs = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = read_i32_code(code, pos, bci, "lookupswitch key")?;
                    let offset = read_i32_code(code, pos + 4, bci, "lookupswitch offset")?;
                    pairs.push((key, offset));
                    pos += 8;
                }
                let len = u16::try_from(pos - bci as usize)
                    .map_err(|_| anyhow!("lookupswitch instruction length exceeds u16::MAX at bci {bci}"))?;
                out.push(Instruction {
                    bci,
                    opcode,
                    len,
                    wide: false,
                    operand: Operand::LookupSwitch {
                        default_offset,
                        pairs,
                    },
                });
            }

            // invokeinterface
            0xB9 => {
                let cp_index = read_u16_code(code, pos, bci, "invokeinterface")?;
                let count = *code
                    .get(pos + 2)
                    .ok_or_else(|| anyhow!("truncated invokeinterface count at bci {bci}"))?;
                let _reserved = *code
                    .get(pos + 3)
                    .ok_or_else(|| anyhow!("truncated invokeinterface reserved byte at bci {bci}"))?;
                pos += 4;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 5,
                    wide: false,
                    operand: Operand::InvokeInterface { cp_index, count },
                });
            }

            // invokedynamic
            0xBA => {
                let cp_index = read_u16_code(code, pos, bci, "invokedynamic")?;
                if pos + 4 > code.len() {
                    bail!("truncated invokedynamic at bci {bci}");
                }
                pos += 4;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 5,
                    wide: false,
                    operand: Operand::InvokeDynamic { cp_index },
                });
            }

            // newarray
            0xBC => {
                let atype = *code
                    .get(pos)
                    .ok_or_else(|| anyhow!("truncated newarray at bci {bci}"))?;
                pos += 1;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 2,
                    wide: false,
                    operand: Operand::NewArray(atype),
                });
            }

            // wide
            0xC4 => {
                let sub_opcode = *code
                    .get(pos)
                    .ok_or_else(|| anyhow!("truncated wide sub-opcode at bci {bci}"))?;
                pos += 1;
                match sub_opcode {
                    0x15..=0x19 | 0x36..=0x3A | 0xA9 => {
                        let idx = read_u16_code(code, pos, bci, "wide local")?;
                        pos += 2;
                        out.push(Instruction {
                            bci,
                            opcode: sub_opcode,
                            len: 4,
                            wide: true,
                            operand: Operand::Local(idx),
                        });
                    }
                    0x84 => {
                        let index = read_u16_code(code, pos, bci, "wide iinc index")?;
                        let delta = read_i16_code(code, pos + 2, bci, "wide iinc const")?;
                        pos += 4;
                        out.push(Instruction {
                            bci,
                            opcode: sub_opcode,
                            len: 6,
                            wide: true,
                            operand: Operand::Iinc { index, delta },
                        });
                    }
                    _ => bail!("invalid wide sub-opcode {sub_opcode:#04x} at bci {bci}"),
                }
            }

            // multianewarray
            0xC5 => {
                let cp_index = read_u16_code(code, pos, bci, "multianewarray")?;
                let dimensions = *code
                    .get(pos + 2)
                    .ok_or_else(|| anyhow!("truncated multianewarray dimensions at bci {bci}"))?;
                pos += 3;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 4,
                    wide: false,
                    operand: Operand::MultiANewArray {
                        cp_index,
                        dimensions,
                    },
                });
            }

            // goto_w, jsr_w
            0xC8 | 0xC9 => {
                let offset = read_i32_code(code, pos, bci, opcode_mnemonic(opcode))?;
                pos += 4;
                out.push(Instruction {
                    bci,
                    opcode,
                    len: 5,
                    wide: false,
                    operand: Operand::Branch(offset),
                });
            }

            _ => bail!("invalid/reserved JVM opcode {opcode:#04x} at bci {bci}"),
        }
    }

    Ok(out)
}

fn read_u16_code(code: &[u8], pos: usize, bci: u32, op: &str) -> Result<u16> {
    let bytes: [u8; 2] = code
        .get(pos..pos + 2)
        .ok_or_else(|| anyhow!("truncated {op} u16 operand at bci {bci}"))?
        .try_into()?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_i16_code(code: &[u8], pos: usize, bci: u32, op: &str) -> Result<i16> {
    let bytes: [u8; 2] = code
        .get(pos..pos + 2)
        .ok_or_else(|| anyhow!("truncated {op} i16 operand at bci {bci}"))?
        .try_into()?;
    Ok(i16::from_be_bytes(bytes))
}

fn read_i32_code(code: &[u8], pos: usize, bci: u32, op: &str) -> Result<i32> {
    let bytes: [u8; 4] = code
        .get(pos..pos + 4)
        .ok_or_else(|| anyhow!("truncated {op} i32 operand at bci {bci}"))?
        .try_into()?;
    Ok(i32::from_be_bytes(bytes))
}

pub fn opcode_mnemonic(opcode: u8) -> &'static str {
    match opcode {
        0x00 => "nop",
        0x01 => "aconst_null",
        0x02 => "iconst_m1",
        0x03 => "iconst_0",
        0x04 => "iconst_1",
        0x05 => "iconst_2",
        0x06 => "iconst_3",
        0x07 => "iconst_4",
        0x08 => "iconst_5",
        0x09 => "lconst_0",
        0x0A => "lconst_1",
        0x0B => "fconst_0",
        0x0C => "fconst_1",
        0x0D => "fconst_2",
        0x0E => "dconst_0",
        0x0F => "dconst_1",
        0x10 => "bipush",
        0x11 => "sipush",
        0x12 => "ldc",
        0x13 => "ldc_w",
        0x14 => "ldc2_w",
        0x15 => "iload",
        0x16 => "lload",
        0x17 => "fload",
        0x18 => "dload",
        0x19 => "aload",
        0x1A => "iload_0",
        0x1B => "iload_1",
        0x1C => "iload_2",
        0x1D => "iload_3",
        0x1E => "lload_0",
        0x1F => "lload_1",
        0x20 => "lload_2",
        0x21 => "lload_3",
        0x22 => "fload_0",
        0x23 => "fload_1",
        0x24 => "fload_2",
        0x25 => "fload_3",
        0x26 => "dload_0",
        0x27 => "dload_1",
        0x28 => "dload_2",
        0x29 => "dload_3",
        0x2A => "aload_0",
        0x2B => "aload_1",
        0x2C => "aload_2",
        0x2D => "aload_3",
        0x2E => "iaload",
        0x2F => "laload",
        0x30 => "faload",
        0x31 => "daload",
        0x32 => "aaload",
        0x33 => "baload",
        0x34 => "caload",
        0x35 => "saload",
        0x36 => "istore",
        0x37 => "lstore",
        0x38 => "fstore",
        0x39 => "dstore",
        0x3A => "astore",
        0x3B => "istore_0",
        0x3C => "istore_1",
        0x3D => "istore_2",
        0x3E => "istore_3",
        0x3F => "lstore_0",
        0x40 => "lstore_1",
        0x41 => "lstore_2",
        0x42 => "lstore_3",
        0x43 => "fstore_0",
        0x44 => "fstore_1",
        0x45 => "fstore_2",
        0x46 => "fstore_3",
        0x47 => "dstore_0",
        0x48 => "dstore_1",
        0x49 => "dstore_2",
        0x4A => "dstore_3",
        0x4B => "astore_0",
        0x4C => "astore_1",
        0x4D => "astore_2",
        0x4E => "astore_3",
        0x4F => "iastore",
        0x50 => "lastore",
        0x51 => "fastore",
        0x52 => "dastore",
        0x53 => "aastore",
        0x54 => "bastore",
        0x55 => "castore",
        0x56 => "sastore",
        0x57 => "pop",
        0x58 => "pop2",
        0x59 => "dup",
        0x5A => "dup_x1",
        0x5B => "dup_x2",
        0x5C => "dup2",
        0x5D => "dup2_x1",
        0x5E => "dup2_x2",
        0x5F => "swap",
        0x60 => "iadd",
        0x61 => "ladd",
        0x62 => "fadd",
        0x63 => "dadd",
        0x64 => "isub",
        0x65 => "lsub",
        0x66 => "fsub",
        0x67 => "dsub",
        0x68 => "imul",
        0x69 => "lmul",
        0x6A => "fmul",
        0x6B => "dmul",
        0x6C => "idiv",
        0x6D => "ldiv",
        0x6E => "fdiv",
        0x6F => "ddiv",
        0x70 => "irem",
        0x71 => "lrem",
        0x72 => "frem",
        0x73 => "drem",
        0x74 => "ineg",
        0x75 => "lneg",
        0x76 => "fneg",
        0x77 => "dneg",
        0x78 => "ishl",
        0x79 => "lshl",
        0x7A => "ishr",
        0x7B => "lshr",
        0x7C => "iushr",
        0x7D => "lushr",
        0x7E => "iand",
        0x7F => "land",
        0x80 => "ior",
        0x81 => "lor",
        0x82 => "ixor",
        0x83 => "lxor",
        0x84 => "iinc",
        0x85 => "i2l",
        0x86 => "i2f",
        0x87 => "i2d",
        0x88 => "l2i",
        0x89 => "l2f",
        0x8A => "l2d",
        0x8B => "f2i",
        0x8C => "f2l",
        0x8D => "f2d",
        0x8E => "d2i",
        0x8F => "d2l",
        0x90 => "d2f",
        0x91 => "i2b",
        0x92 => "i2c",
        0x93 => "i2s",
        0x94 => "lcmp",
        0x95 => "fcmpl",
        0x96 => "fcmpg",
        0x97 => "dcmpl",
        0x98 => "dcmpg",
        0x99 => "ifeq",
        0x9A => "ifne",
        0x9B => "iflt",
        0x9C => "ifge",
        0x9D => "ifgt",
        0x9E => "ifle",
        0x9F => "if_icmpeq",
        0xA0 => "if_icmpne",
        0xA1 => "if_icmplt",
        0xA2 => "if_icmpge",
        0xA3 => "if_icmpgt",
        0xA4 => "if_icmple",
        0xA5 => "if_acmpeq",
        0xA6 => "if_acmpne",
        0xA7 => "goto",
        0xA8 => "jsr",
        0xA9 => "ret",
        0xAA => "tableswitch",
        0xAB => "lookupswitch",
        0xAC => "ireturn",
        0xAD => "lreturn",
        0xAE => "freturn",
        0xAF => "dreturn",
        0xB0 => "areturn",
        0xB1 => "return",
        0xB2 => "getstatic",
        0xB3 => "putstatic",
        0xB4 => "getfield",
        0xB5 => "putfield",
        0xB6 => "invokevirtual",
        0xB7 => "invokespecial",
        0xB8 => "invokestatic",
        0xB9 => "invokeinterface",
        0xBA => "invokedynamic",
        0xBB => "new",
        0xBC => "newarray",
        0xBD => "anewarray",
        0xBE => "arraylength",
        0xBF => "athrow",
        0xC0 => "checkcast",
        0xC1 => "instanceof",
        0xC2 => "monitorenter",
        0xC3 => "monitorexit",
        0xC4 => "wide",
        0xC5 => "multianewarray",
        0xC6 => "ifnull",
        0xC7 => "ifnonnull",
        0xC8 => "goto_w",
        0xC9 => "jsr_w",
        0xCA => "breakpoint",
        0xFE => "impdep1",
        0xFF => "impdep2",
        _ => "unknown",
    }
}

pub fn parse_descriptor_param_types(descriptor: &str) -> Vec<&str> {
    let bytes = descriptor.as_bytes();
    if bytes.first().copied() != Some(b'(') {
        return Vec::new();
    }
    let mut params = Vec::new();
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b')' {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' => {
                i += 1;
                params.push(&descriptor[start..i]);
            }
            b'L' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b';' {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b';' {
                    i += 1;
                    params.push(&descriptor[start..i]);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    params
}

pub fn descriptor_param_count(descriptor: &str) -> usize {
    parse_descriptor_param_types(descriptor).len()
}

pub fn descriptor_param_slots(descriptor: &str) -> usize {
    parse_descriptor_param_types(descriptor)
        .into_iter()
        .map(|ty| if ty == "J" || ty == "D" { 2 } else { 1 })
        .sum()
}

pub fn descriptor_return_type(descriptor: &str) -> &str {
    match descriptor.find(')') {
        Some(idx) => &descriptor[idx + 1..],
        None => "",
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_builder {
    use super::*;
    use std::collections::HashMap;

    #[derive(Clone)]
    enum CpEntry {
        Placeholder,
        Utf8(String),
        Integer(i32),
        Float(f32),
        Long(i64),
        Double(f64),
        Class(u16),
        StringConst(u16),
        Fieldref(u16, u16),
        Methodref(u16, u16),
        InterfaceMethodref(u16, u16),
        NameAndType(u16, u16),
        MethodHandle(u8, u16),
        MethodType(u16),
        InvokeDynamic(u16, u16),
    }

    struct BuiltField {
        access_flags: u16,
        name_idx: u16,
        desc_idx: u16,
        annotations: Vec<AnnotationInfo>,
        constant_value_index: Option<u16>,
    }

    struct BuiltMethod {
        access_flags: u16,
        name_idx: u16,
        desc_idx: u16,
        max_stack: u16,
        max_locals: u16,
        code: Option<Vec<u8>>,
        exceptions: Vec<ExceptionHandler>,
        line_numbers: Vec<LineNumberEntry>,
        local_variables: Vec<LocalVariableEntry>,
        annotations: Vec<AnnotationInfo>,
        declared_exceptions: Vec<String>,
    }

    struct BuiltRecordComponent {
        name: String,
        descriptor: String,
        annotations: Vec<AnnotationInfo>,
    }

    pub struct ClassBuilder {
        minor_version: u16,
        major_version: u16,
        access_flags: u16,
        this_class: String,
        super_class: Option<String>,
        interfaces: Vec<String>,
        cp: Vec<CpEntry>,
        utf8_cache: HashMap<String, u16>,
        class_cache: HashMap<String, u16>,
        fields: Vec<BuiltField>,
        methods: Vec<BuiltMethod>,
        bootstrap_methods: Vec<BootstrapMethod>,
        source_file: Option<String>,
        annotations: Vec<AnnotationInfo>,
        nest_host: Option<String>,
        nest_members: Vec<String>,
        record_components: Vec<BuiltRecordComponent>,
        permitted_subclasses: Vec<String>,
    }

    impl ClassBuilder {
        pub fn new(this_class: &str) -> Self {
            Self {
                minor_version: 0,
                major_version: 65,
                access_flags: ACC_PUBLIC | ACC_SUPER,
                this_class: this_class.to_string(),
                super_class: Some("java/lang/Object".to_string()),
                interfaces: Vec::new(),
                cp: vec![CpEntry::Placeholder],
                utf8_cache: HashMap::new(),
                class_cache: HashMap::new(),
                fields: Vec::new(),
                methods: Vec::new(),
                bootstrap_methods: Vec::new(),
                source_file: None,
                annotations: Vec::new(),
                nest_host: None,
                nest_members: Vec::new(),
                record_components: Vec::new(),
                permitted_subclasses: Vec::new(),
            }
        }

        pub fn version(&mut self, major: u16, minor: u16) -> &mut Self {
            self.major_version = major;
            self.minor_version = minor;
            self
        }

        pub fn access_flags(&mut self, flags: u16) -> &mut Self {
            self.access_flags = flags;
            self
        }

        pub fn super_class(&mut self, super_cls: Option<&str>) -> &mut Self {
            self.super_class = super_cls.map(ToString::to_string);
            self
        }

        pub fn add_interface(&mut self, iface: &str) -> &mut Self {
            self.interfaces.push(iface.to_string());
            self
        }

        pub fn set_source_file(&mut self, name: &str) -> &mut Self {
            self.source_file = Some(name.to_string());
            self
        }

        pub fn add_class_annotation(&mut self, ann: AnnotationInfo) -> &mut Self {
            self.annotations.push(ann);
            self
        }

        pub fn set_nest_host(&mut self, host: &str) -> &mut Self {
            self.nest_host = Some(host.to_string());
            self
        }

        pub fn add_nest_member(&mut self, member: &str) -> &mut Self {
            self.nest_members.push(member.to_string());
            self
        }

        pub fn add_record_component(
            &mut self,
            name: &str,
            descriptor: &str,
            annotations: Vec<AnnotationInfo>,
        ) -> &mut Self {
            self.record_components.push(BuiltRecordComponent {
                name: name.to_string(),
                descriptor: descriptor.to_string(),
                annotations,
            });
            self
        }

        pub fn add_permitted_subclass(&mut self, subclass: &str) -> &mut Self {
            self.permitted_subclasses.push(subclass.to_string());
            self
        }

        pub fn add_utf8(&mut self, s: &str) -> u16 {
            if let Some(&idx) = self.utf8_cache.get(s) {
                return idx;
            }
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Utf8(s.to_string()));
            self.utf8_cache.insert(s.to_string(), idx);
            idx
        }

        pub fn add_class(&mut self, name: &str) -> u16 {
            if let Some(&idx) = self.class_cache.get(name) {
                return idx;
            }
            let name_idx = self.add_utf8(name);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Class(name_idx));
            self.class_cache.insert(name.to_string(), idx);
            idx
        }

        pub fn add_name_and_type(&mut self, name: &str, desc: &str) -> u16 {
            let name_idx = self.add_utf8(name);
            let desc_idx = self.add_utf8(desc);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::NameAndType(name_idx, desc_idx));
            idx
        }

        pub fn add_fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let cls_idx = self.add_class(owner);
            let nat_idx = self.add_name_and_type(name, desc);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Fieldref(cls_idx, nat_idx));
            idx
        }

        pub fn add_methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let cls_idx = self.add_class(owner);
            let nat_idx = self.add_name_and_type(name, desc);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Methodref(cls_idx, nat_idx));
            idx
        }

        pub fn add_interface_methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let cls_idx = self.add_class(owner);
            let nat_idx = self.add_name_and_type(name, desc);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::InterfaceMethodref(cls_idx, nat_idx));
            idx
        }

        pub fn add_method_handle(&mut self, ref_kind: u8, ref_index: u16) -> u16 {
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::MethodHandle(ref_kind, ref_index));
            idx
        }

        pub fn add_method_type(&mut self, descriptor: &str) -> u16 {
            let desc_idx = self.add_utf8(descriptor);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::MethodType(desc_idx));
            idx
        }

        pub fn add_invoke_dynamic(&mut self, bsm_attr_index: u16, name: &str, desc: &str) -> u16 {
            let nat_idx = self.add_name_and_type(name, desc);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::InvokeDynamic(bsm_attr_index, nat_idx));
            idx
        }

        pub fn add_string(&mut self, s: &str) -> u16 {
            let utf8_idx = self.add_utf8(s);
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::StringConst(utf8_idx));
            idx
        }

        pub fn add_integer(&mut self, v: i32) -> u16 {
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Integer(v));
            idx
        }

        pub fn add_float(&mut self, v: f32) -> u16 {
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Float(v));
            idx
        }

        pub fn add_long(&mut self, v: i64) -> u16 {
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Long(v));
            self.cp.push(CpEntry::Placeholder);
            idx
        }

        pub fn add_double(&mut self, v: f64) -> u16 {
            let idx = self.cp.len() as u16;
            self.cp.push(CpEntry::Double(v));
            self.cp.push(CpEntry::Placeholder);
            idx
        }

        pub fn add_bootstrap_method(&mut self, method_ref: u16, arguments: Vec<u16>) -> u16 {
            let idx = self.bootstrap_methods.len() as u16;
            self.bootstrap_methods.push(BootstrapMethod {
                method_ref,
                arguments,
            });
            idx
        }

        pub fn add_field(&mut self, access_flags: u16, name: &str, descriptor: &str) -> &mut Self {
            self.add_field_with_annotations(access_flags, name, descriptor, Vec::new(), None)
        }

        pub fn add_field_with_annotations(
            &mut self,
            access_flags: u16,
            name: &str,
            descriptor: &str,
            annotations: Vec<AnnotationInfo>,
            constant_value_index: Option<u16>,
        ) -> &mut Self {
            let name_idx = self.add_utf8(name);
            let desc_idx = self.add_utf8(descriptor);
            self.fields.push(BuiltField {
                access_flags,
                name_idx,
                desc_idx,
                annotations,
                constant_value_index,
            });
            self
        }

        pub fn add_method(
            &mut self,
            access_flags: u16,
            name: &str,
            descriptor: &str,
            code: Option<Vec<u8>>,
        ) -> &mut Self {
            self.add_method_full(
                access_flags,
                name,
                descriptor,
                4,
                4,
                code,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        }

        #[allow(clippy::too_many_arguments)]
        pub fn add_method_full(
            &mut self,
            access_flags: u16,
            name: &str,
            descriptor: &str,
            max_stack: u16,
            max_locals: u16,
            code: Option<Vec<u8>>,
            exceptions: Vec<ExceptionHandler>,
            line_numbers: Vec<LineNumberEntry>,
            local_variables: Vec<LocalVariableEntry>,
            annotations: Vec<AnnotationInfo>,
            declared_exceptions: Vec<String>,
        ) -> &mut Self {
            let name_idx = self.add_utf8(name);
            let desc_idx = self.add_utf8(descriptor);
            self.methods.push(BuiltMethod {
                access_flags,
                name_idx,
                desc_idx,
                max_stack,
                max_locals,
                code,
                exceptions,
                line_numbers,
                local_variables,
                annotations,
                declared_exceptions,
            });
            self
        }

        fn encode_annotations(&mut self, anns: &[AnnotationInfo]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
            let vis: Vec<&AnnotationInfo> = anns.iter().filter(|a| a.visible).collect();
            let invis: Vec<&AnnotationInfo> = anns.iter().filter(|a| !a.visible).collect();
            let encode_list = |builder: &mut ClassBuilder, list: &[&AnnotationInfo]| -> Vec<u8> {
                let mut buf = Vec::new();
                push_u16(&mut buf, list.len() as u16);
                for ann in list {
                    let type_idx = builder.add_utf8(&ann.descriptor);
                    push_u16(&mut buf, type_idx);
                    push_u16(&mut buf, ann.elements.len() as u16);
                    for (k, v) in &ann.elements {
                        let k_idx = builder.add_utf8(k);
                        push_u16(&mut buf, k_idx);
                        buf.push(b's');
                        let v_idx = builder.add_utf8(v);
                        push_u16(&mut buf, v_idx);
                    }
                }
                buf
            };
            let vis_bytes = if vis.is_empty() {
                None
            } else {
                Some(encode_list(self, &vis))
            };
            let invis_bytes = if invis.is_empty() {
                None
            } else {
                Some(encode_list(self, &invis))
            };
            (vis_bytes, invis_bytes)
        }

        pub fn build(&mut self) -> Vec<u8> {
            let this_cls_idx = self.add_class(&self.this_class.clone());
            let super_cls_idx = self
                .super_class
                .clone()
                .map(|s| self.add_class(&s))
                .unwrap_or(0);
            let iface_indices: Vec<u16> = self
                .interfaces
                .clone()
                .iter()
                .map(|i| self.add_class(i))
                .collect();

            // Pre-populate all attribute name UTF-8 entries before encoding fields/methods/class attrs.
            let attr_constant_value = self.add_utf8("ConstantValue");
            let attr_code = self.add_utf8("Code");
            let attr_line_number_table = self.add_utf8("LineNumberTable");
            let attr_local_var_table = self.add_utf8("LocalVariableTable");
            let attr_exceptions = self.add_utf8("Exceptions");
            let attr_source_file = self.add_utf8("SourceFile");
            let attr_bootstrap_methods = self.add_utf8("BootstrapMethods");
            let attr_rva = self.add_utf8("RuntimeVisibleAnnotations");
            let attr_riva = self.add_utf8("RuntimeInvisibleAnnotations");
            let attr_nest_host = self.add_utf8("NestHost");
            let attr_nest_members = self.add_utf8("NestMembers");
            let attr_record = self.add_utf8("Record");
            let attr_permitted_subclasses = self.add_utf8("PermittedSubclasses");

            let source_file_idx = self.source_file.clone().map(|s| self.add_utf8(&s));
            let nest_host_idx = self.nest_host.clone().map(|s| self.add_class(&s));
            let nest_member_indices: Vec<u16> = self
                .nest_members
                .clone()
                .iter()
                .map(|m| self.add_class(m))
                .collect();
            let permitted_subclass_indices: Vec<u16> = self
                .permitted_subclasses
                .clone()
                .iter()
                .map(|s| self.add_class(s))
                .collect();

            // Pre-build fields section (which may add annotation UTF-8s to CP).
            let mut fields_buf = Vec::new();
            let fields = std::mem::take(&mut self.fields);
            push_u16(&mut fields_buf, fields.len() as u16);
            for f in &fields {
                push_u16(&mut fields_buf, f.access_flags);
                push_u16(&mut fields_buf, f.name_idx);
                push_u16(&mut fields_buf, f.desc_idx);
                let (vis, invis) = self.encode_annotations(&f.annotations);
                let mut attr_count = 0u16;
                if f.constant_value_index.is_some() {
                    attr_count += 1;
                }
                if vis.is_some() {
                    attr_count += 1;
                }
                if invis.is_some() {
                    attr_count += 1;
                }
                push_u16(&mut fields_buf, attr_count);
                if let Some(cv_idx) = f.constant_value_index {
                    push_u16(&mut fields_buf, attr_constant_value);
                    push_u32(&mut fields_buf, 2);
                    push_u16(&mut fields_buf, cv_idx);
                }
                if let Some(payload) = vis {
                    push_u16(&mut fields_buf, attr_rva);
                    push_u32(&mut fields_buf, payload.len() as u32);
                    fields_buf.extend_from_slice(&payload);
                }
                if let Some(payload) = invis {
                    push_u16(&mut fields_buf, attr_riva);
                    push_u32(&mut fields_buf, payload.len() as u32);
                    fields_buf.extend_from_slice(&payload);
                }
            }
            self.fields = fields;

            // Pre-build methods section (which may add catch/localvar/annotation CP entries).
            let mut methods_buf = Vec::new();
            let methods = std::mem::take(&mut self.methods);
            push_u16(&mut methods_buf, methods.len() as u16);
            for m in &methods {
                push_u16(&mut methods_buf, m.access_flags);
                push_u16(&mut methods_buf, m.name_idx);
                push_u16(&mut methods_buf, m.desc_idx);

                let (vis, invis) = self.encode_annotations(&m.annotations);
                let mut attr_count = 0u16;
                if m.code.is_some() {
                    attr_count += 1;
                }
                if !m.declared_exceptions.is_empty() {
                    attr_count += 1;
                }
                if vis.is_some() {
                    attr_count += 1;
                }
                if invis.is_some() {
                    attr_count += 1;
                }
                push_u16(&mut methods_buf, attr_count);

                if let Some(code) = &m.code {
                    let mut code_payload = Vec::new();
                    push_u16(&mut code_payload, m.max_stack);
                    push_u16(&mut code_payload, m.max_locals);
                    push_u32(&mut code_payload, code.len() as u32);
                    code_payload.extend_from_slice(code);

                    push_u16(&mut code_payload, m.exceptions.len() as u16);
                    for ex in &m.exceptions {
                        push_u16(&mut code_payload, ex.start_pc);
                        push_u16(&mut code_payload, ex.end_pc);
                        push_u16(&mut code_payload, ex.handler_pc);
                        let catch_idx = ex
                            .catch_type
                            .as_deref()
                            .map(|c| self.add_class(c))
                            .unwrap_or(0);
                        push_u16(&mut code_payload, catch_idx);
                    }

                    let mut sub_count = 0u16;
                    if !m.line_numbers.is_empty() {
                        sub_count += 1;
                    }
                    if !m.local_variables.is_empty() {
                        sub_count += 1;
                    }
                    push_u16(&mut code_payload, sub_count);

                    if !m.line_numbers.is_empty() {
                        push_u16(&mut code_payload, attr_line_number_table);
                        push_u32(&mut code_payload, (2 + m.line_numbers.len() * 4) as u32);
                        push_u16(&mut code_payload, m.line_numbers.len() as u16);
                        for ln in &m.line_numbers {
                            push_u16(&mut code_payload, ln.start_pc);
                            push_u16(&mut code_payload, ln.line_number);
                        }
                    }

                    if !m.local_variables.is_empty() {
                        push_u16(&mut code_payload, attr_local_var_table);
                        push_u32(&mut code_payload, (2 + m.local_variables.len() * 10) as u32);
                        push_u16(&mut code_payload, m.local_variables.len() as u16);
                        for lv in &m.local_variables {
                            let lv_name = self.add_utf8(&lv.name);
                            let lv_desc = self.add_utf8(&lv.descriptor);
                            push_u16(&mut code_payload, lv.start_pc);
                            push_u16(&mut code_payload, lv.length);
                            push_u16(&mut code_payload, lv_name);
                            push_u16(&mut code_payload, lv_desc);
                            push_u16(&mut code_payload, lv.index);
                        }
                    }

                    push_u16(&mut methods_buf, attr_code);
                    push_u32(&mut methods_buf, code_payload.len() as u32);
                    methods_buf.extend_from_slice(&code_payload);
                }

                if !m.declared_exceptions.is_empty() {
                    push_u16(&mut methods_buf, attr_exceptions);
                    push_u32(
                        &mut methods_buf,
                        (2 + m.declared_exceptions.len() * 2) as u32,
                    );
                    push_u16(&mut methods_buf, m.declared_exceptions.len() as u16);
                    for ex_cls in &m.declared_exceptions {
                        let ex_idx = self.add_class(ex_cls);
                        push_u16(&mut methods_buf, ex_idx);
                    }
                }

                if let Some(payload) = vis {
                    push_u16(&mut methods_buf, attr_rva);
                    push_u32(&mut methods_buf, payload.len() as u32);
                    methods_buf.extend_from_slice(&payload);
                }
                if let Some(payload) = invis {
                    push_u16(&mut methods_buf, attr_riva);
                    push_u32(&mut methods_buf, payload.len() as u32);
                    methods_buf.extend_from_slice(&payload);
                }
            }
            self.methods = methods;

            // Pre-build class attributes (which may add annotation UTF-8s).
            let anns = std::mem::take(&mut self.annotations);
            let (cls_vis, cls_invis) = self.encode_annotations(&anns);
            self.annotations = anns;

            let rec_comps = std::mem::take(&mut self.record_components);
            let rec_payload = if rec_comps.is_empty() {
                None
            } else {
                let mut payload = Vec::new();
                push_u16(&mut payload, rec_comps.len() as u16);
                for comp in &rec_comps {
                    let name_idx = self.add_utf8(&comp.name);
                    let desc_idx = self.add_utf8(&comp.descriptor);
                    let (vis, invis) = self.encode_annotations(&comp.annotations);
                    let mut c_attr_count = 0u16;
                    if vis.is_some() {
                        c_attr_count += 1;
                    }
                    if invis.is_some() {
                        c_attr_count += 1;
                    }
                    push_u16(&mut payload, name_idx);
                    push_u16(&mut payload, desc_idx);
                    push_u16(&mut payload, c_attr_count);
                    if let Some(a_bytes) = vis {
                        push_u16(&mut payload, attr_rva);
                        push_u32(&mut payload, a_bytes.len() as u32);
                        payload.extend_from_slice(&a_bytes);
                    }
                    if let Some(a_bytes) = invis {
                        push_u16(&mut payload, attr_riva);
                        push_u32(&mut payload, a_bytes.len() as u32);
                        payload.extend_from_slice(&a_bytes);
                    }
                }
                Some(payload)
            };
            self.record_components = rec_comps;

            let mut cls_attrs_buf = Vec::new();
            let mut cls_attr_count = 0u16;
            if source_file_idx.is_some() {
                cls_attr_count += 1;
            }
            if !self.bootstrap_methods.is_empty() {
                cls_attr_count += 1;
            }
            if cls_vis.is_some() {
                cls_attr_count += 1;
            }
            if cls_invis.is_some() {
                cls_attr_count += 1;
            }
            if nest_host_idx.is_some() {
                cls_attr_count += 1;
            }
            if !nest_member_indices.is_empty() {
                cls_attr_count += 1;
            }
            if rec_payload.is_some() {
                cls_attr_count += 1;
            }
            if !permitted_subclass_indices.is_empty() {
                cls_attr_count += 1;
            }
            push_u16(&mut cls_attrs_buf, cls_attr_count);

            if let Some(sf_idx) = source_file_idx {
                push_u16(&mut cls_attrs_buf, attr_source_file);
                push_u32(&mut cls_attrs_buf, 2);
                push_u16(&mut cls_attrs_buf, sf_idx);
            }
            if !self.bootstrap_methods.is_empty() {
                let mut bsm_payload = Vec::new();
                push_u16(&mut bsm_payload, self.bootstrap_methods.len() as u16);
                for bsm in &self.bootstrap_methods {
                    push_u16(&mut bsm_payload, bsm.method_ref);
                    push_u16(&mut bsm_payload, bsm.arguments.len() as u16);
                    for &arg in &bsm.arguments {
                        push_u16(&mut bsm_payload, arg);
                    }
                }
                push_u16(&mut cls_attrs_buf, attr_bootstrap_methods);
                push_u32(&mut cls_attrs_buf, bsm_payload.len() as u32);
                cls_attrs_buf.extend_from_slice(&bsm_payload);
            }
            if let Some(payload) = cls_vis {
                push_u16(&mut cls_attrs_buf, attr_rva);
                push_u32(&mut cls_attrs_buf, payload.len() as u32);
                cls_attrs_buf.extend_from_slice(&payload);
            }
            if let Some(payload) = cls_invis {
                push_u16(&mut cls_attrs_buf, attr_riva);
                push_u32(&mut cls_attrs_buf, payload.len() as u32);
                cls_attrs_buf.extend_from_slice(&payload);
            }
            if let Some(nh_idx) = nest_host_idx {
                push_u16(&mut cls_attrs_buf, attr_nest_host);
                push_u32(&mut cls_attrs_buf, 2);
                push_u16(&mut cls_attrs_buf, nh_idx);
            }
            if !nest_member_indices.is_empty() {
                push_u16(&mut cls_attrs_buf, attr_nest_members);
                push_u32(&mut cls_attrs_buf, (2 + nest_member_indices.len() * 2) as u32);
                push_u16(&mut cls_attrs_buf, nest_member_indices.len() as u16);
                for idx in nest_member_indices {
                    push_u16(&mut cls_attrs_buf, idx);
                }
            }
            if let Some(payload) = rec_payload {
                push_u16(&mut cls_attrs_buf, attr_record);
                push_u32(&mut cls_attrs_buf, payload.len() as u32);
                cls_attrs_buf.extend_from_slice(&payload);
            }
            if !permitted_subclass_indices.is_empty() {
                push_u16(&mut cls_attrs_buf, attr_permitted_subclasses);
                push_u32(
                    &mut cls_attrs_buf,
                    (2 + permitted_subclass_indices.len() * 2) as u32,
                );
                push_u16(&mut cls_attrs_buf, permitted_subclass_indices.len() as u16);
                for idx in permitted_subclass_indices {
                    push_u16(&mut cls_attrs_buf, idx);
                }
            }

            // Emit final classfile bytes.
            let mut out = Vec::new();
            push_u32(&mut out, CLASSFILE_MAGIC);
            push_u16(&mut out, self.minor_version);
            push_u16(&mut out, self.major_version);
            push_u16(&mut out, self.cp.len() as u16);
            for entry in &self.cp[1..] {
                match entry {
                    CpEntry::Placeholder => {}
                    CpEntry::Utf8(s) => {
                        out.push(CP_UTF8);
                        push_u16(&mut out, s.len() as u16);
                        out.extend_from_slice(s.as_bytes());
                    }
                    CpEntry::Integer(v) => {
                        out.push(CP_INTEGER);
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    CpEntry::Float(v) => {
                        out.push(CP_FLOAT);
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    CpEntry::Long(v) => {
                        out.push(CP_LONG);
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    CpEntry::Double(v) => {
                        out.push(CP_DOUBLE);
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    CpEntry::Class(idx) => {
                        out.push(CP_CLASS);
                        push_u16(&mut out, *idx);
                    }
                    CpEntry::StringConst(idx) => {
                        out.push(CP_STRING);
                        push_u16(&mut out, *idx);
                    }
                    CpEntry::Fieldref(cls, nat) => {
                        out.push(CP_FIELDREF);
                        push_u16(&mut out, *cls);
                        push_u16(&mut out, *nat);
                    }
                    CpEntry::Methodref(cls, nat) => {
                        out.push(CP_METHODREF);
                        push_u16(&mut out, *cls);
                        push_u16(&mut out, *nat);
                    }
                    CpEntry::InterfaceMethodref(cls, nat) => {
                        out.push(CP_INTERFACE_METHODREF);
                        push_u16(&mut out, *cls);
                        push_u16(&mut out, *nat);
                    }
                    CpEntry::NameAndType(n, d) => {
                        out.push(CP_NAME_AND_TYPE);
                        push_u16(&mut out, *n);
                        push_u16(&mut out, *d);
                    }
                    CpEntry::MethodHandle(kind, idx) => {
                        out.push(CP_METHOD_HANDLE);
                        out.push(*kind);
                        push_u16(&mut out, *idx);
                    }
                    CpEntry::MethodType(idx) => {
                        out.push(CP_METHOD_TYPE);
                        push_u16(&mut out, *idx);
                    }
                    CpEntry::InvokeDynamic(bsm, nat) => {
                        out.push(CP_INVOKE_DYNAMIC);
                        push_u16(&mut out, *bsm);
                        push_u16(&mut out, *nat);
                    }
                }
            }

            push_u16(&mut out, self.access_flags);
            push_u16(&mut out, this_cls_idx);
            push_u16(&mut out, super_cls_idx);
            push_u16(&mut out, iface_indices.len() as u16);
            for idx in iface_indices {
                push_u16(&mut out, idx);
            }
            out.extend_from_slice(&fields_buf);
            out.extend_from_slice(&methods_buf);
            out.extend_from_slice(&cls_attrs_buf);
            out
        }
    }

    fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::test_builder::ClassBuilder;
    use super::*;
    use std::mem::size_of;

    #[test]
    fn cp_slot_is_8_bytes() {
        assert_eq!(size_of::<CpSlot>(), 8);
    }

    #[test]
    fn parses_class_metadata_fields_methods_and_attributes() {
        let mut b = ClassBuilder::new("com/example/Demo");
        b.version(65, 0)
            .access_flags(ACC_PUBLIC | ACC_FINAL | ACC_SUPER)
            .add_interface("java/io/Serializable")
            .set_source_file("Demo.java");

        let cv_idx = b.add_integer(42);
        let long_idx = b.add_long(9_876_543_210);
        let double_idx = b.add_double(3.5);
        let float_idx = b.add_float(1.25);
        let str_idx = b.add_string("hello");

        b.add_field_with_annotations(
            ACC_PUBLIC | ACC_STATIC | ACC_FINAL,
            "ANSWER",
            "I",
            vec![AnnotationInfo {
                descriptor: "Lcom/example/Tag;".to_string(),
                visible: true,
                elements: vec![("value".to_string(), "primary".to_string())],
            }],
            Some(cv_idx),
        );

        let print_ref = b.add_methodref("java/io/PrintStream", "println", "(Ljava/lang/String;)V");
        let code = vec![
            0x12, str_idx as u8, // ldc "hello"
            0xB8, (print_ref >> 8) as u8, print_ref as u8, // invokestatic (just testing decode)
            0xB1, // return
        ];

        b.add_method_full(
            ACC_PUBLIC | ACC_STATIC,
            "run",
            "([Ljava/lang/String;J)V",
            2,
            3,
            Some(code),
            vec![ExceptionHandler {
                start_pc: 0,
                end_pc: 5,
                handler_pc: 5,
                catch_type: Some("java/lang/RuntimeException".to_string()),
            }],
            vec![
                LineNumberEntry {
                    start_pc: 0,
                    line_number: 10,
                },
                LineNumberEntry {
                    start_pc: 5,
                    line_number: 12,
                },
            ],
            vec![LocalVariableEntry {
                start_pc: 0,
                length: 6,
                name: "args".to_string(),
                descriptor: "[Ljava/lang/String;".to_string(),
                index: 0,
            }],
            vec![AnnotationInfo {
                descriptor: "Lorg/junit/Test;".to_string(),
                visible: true,
                elements: vec![],
            }],
            vec!["java/io/IOException".to_string()],
        );

        let bytes = b.build();
        let cls = parse_class(&bytes).expect("parse_class");

        assert_eq!(cls.major_version, 65);
        assert_eq!(cls.minor_version, 0);
        assert_eq!(cls.this_class, "com/example/Demo");
        assert_eq!(cls.super_class.as_deref(), Some("java/lang/Object"));
        assert_eq!(cls.interfaces, vec![Cow::Borrowed("java/io/Serializable")]);
        assert_eq!(cls.source_file.as_deref(), Some("Demo.java"));

        // Verify Long/Double 2-slot constant pool layout.
        assert_eq!(cls.cp.long_const(long_idx).unwrap(), 9_876_543_210);
        assert!(cls.cp.slot(long_idx + 1).is_none());
        assert_eq!(cls.cp.double_const(double_idx).unwrap(), 3.5);
        assert!(cls.cp.slot(double_idx + 1).is_none());
        assert_eq!(cls.cp.float_const(float_idx).unwrap(), 1.25);
        assert_eq!(cls.cp.string_const(str_idx).unwrap(), "hello");

        assert_eq!(cls.fields.len(), 1);
        assert_eq!(cls.fields[0].name, "ANSWER");
        assert_eq!(cls.fields[0].constant_value_index, Some(cv_idx));
        assert_eq!(cls.fields[0].annotations[0].descriptor, "Lcom/example/Tag;");

        assert_eq!(cls.methods.len(), 1);
        let m = &cls.methods[0];
        assert_eq!(m.name, "run");
        assert_eq!(m.declared_exceptions, vec!["java/io/IOException"]);
        let cv = m.code.as_ref().unwrap();
        assert_eq!(cv.line_for_bci(0), Some(10));
        assert_eq!(cv.line_for_bci(4), Some(10));
        assert_eq!(cv.line_for_bci(5), Some(12));
        assert_eq!(cv.bcis_for_line(12), vec![5]);
        assert_eq!(cv.local_variables[0].name, "args");
        assert_eq!(
            cv.exception_table[0].catch_type.as_deref(),
            Some("java/lang/RuntimeException")
        );

        let insns = cv.decode_instructions().unwrap();
        assert_eq!(insns.len(), 3);
        assert_eq!(insns[0].opcode, 0x12);
        assert_eq!(insns[0].operand, Operand::CpIndex(str_idx));
        assert_eq!(insns[1].opcode, 0xB8);
        assert_eq!(insns[1].operand, Operand::CpIndex(print_ref));
        assert_eq!(insns[2].opcode, 0xB1);
        assert_eq!(insns[2].operand, Operand::None);
    }

    #[test]
    fn resolves_lambda_metafactory_target() {
        let mut b = ClassBuilder::new("com/example/Lam");
        let mf_ref = b.add_methodref(
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let mf_mh = b.add_method_handle(6, mf_ref); // REF_invokeStatic
        let sam_mt = b.add_method_type("()V");
        let impl_ref = b.add_methodref("com/example/Lam", "lambda$main$0", "()V");
        let impl_mh = b.add_method_handle(6, impl_ref);
        let inst_mt = b.add_method_type("()V");

        let bsm_idx = b.add_bootstrap_method(mf_mh, vec![sam_mt, impl_mh, inst_mt]);
        let indy_idx = b.add_invoke_dynamic(bsm_idx, "run", "()Ljava/lang/Runnable;");

        let bytes = b.build();
        let cls = parse_class(&bytes).unwrap();

        let target = cls
            .resolve_invokedynamic_target(indy_idx)
            .expect("should resolve lambda target");
        assert_eq!(target.bsm_index, bsm_idx);
        assert_eq!(target.impl_ref_kind, 6);
        assert_eq!(target.impl_owner, "com/example/Lam");
        assert_eq!(target.impl_name, "lambda$main$0");
        assert_eq!(target.impl_descriptor, "()V");
    }

    #[test]
    fn decodes_wide_tableswitch_lookupswitch_and_all_202_opcodes() {
        // Test wide iload + wide iinc + tableswitch + lookupswitch + invokeinterface + invokedynamic + multianewarray + goto_w
        let code = vec![
            // bci 0: wide iload 0x0102
            0xC4, 0x15, 0x01, 0x02,
            // bci 4: wide iinc 0x0010 by -5 (0xFFFB)
            0xC4, 0x84, 0x00, 0x10, 0xFF, 0xFB,
            // bci 10: tableswitch (pos=11 -> pad 1 byte to 12)
            0xAA, 0x00,
            0x00, 0x00, 0x00, 0x20, // default = 32
            0x00, 0x00, 0x00, 0x01, // low = 1
            0x00, 0x00, 0x00, 0x02, // high = 2
            0x00, 0x00, 0x00, 0x10, // offset[1] = 16
            0x00, 0x00, 0x00, 0x18, // offset[2] = 24
            // bci 32: lookupswitch (pos=33 -> pad 3 bytes to 36)
            0xAB, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x10, // default = 16
            0x00, 0x00, 0x00, 0x01, // npairs = 1
            0x00, 0x00, 0x00, 0x07, // key = 7
            0x00, 0x00, 0x00, 0x0C, // offset = 12
            // bci 52: invokeinterface #3, count=2, 0
            0xB9, 0x00, 0x03, 0x02, 0x00,
            // bci 57: invokedynamic #4, 0, 0
            0xBA, 0x00, 0x04, 0x00, 0x00,
            // bci 62: multianewarray #5, dims=3
            0xC5, 0x00, 0x05, 0x03,
            // bci 66: goto_w -10
            0xC8, 0xFF, 0xFF, 0xFF, 0xF6,
        ];

        let insns = decode_bytecode(&code).unwrap();
        assert_eq!(insns.len(), 8);

        assert_eq!(insns[0].bci, 0);
        assert_eq!(insns[0].opcode, 0x15);
        assert_eq!(insns[0].len, 4);
        assert!(insns[0].wide);
        assert_eq!(insns[0].operand, Operand::Local(0x0102));

        assert_eq!(insns[1].bci, 4);
        assert_eq!(insns[1].opcode, 0x84);
        assert_eq!(insns[1].len, 6);
        assert!(insns[1].wide);
        assert_eq!(insns[1].operand, Operand::Iinc { index: 0x0010, delta: -5 });

        assert_eq!(insns[2].bci, 10);
        assert_eq!(insns[2].len, 22);
        assert_eq!(
            insns[2].operand,
            Operand::TableSwitch {
                default_offset: 32,
                low: 1,
                high: 2,
                offsets: vec![16, 24],
            }
        );

        assert_eq!(insns[3].bci, 32);
        assert_eq!(insns[3].len, 20);
        assert_eq!(
            insns[3].operand,
            Operand::LookupSwitch {
                default_offset: 16,
                pairs: vec![(7, 12)],
            }
        );

        assert_eq!(
            insns[4].operand,
            Operand::InvokeInterface { cp_index: 3, count: 2 }
        );
        assert_eq!(
            insns[5].operand,
            Operand::InvokeDynamic { cp_index: 4 }
        );
        assert_eq!(
            insns[6].operand,
            Operand::MultiANewArray { cp_index: 5, dimensions: 3 }
        );
        assert_eq!(insns[7].operand, Operand::Branch(-10));

        // Verify all 202 opcodes (0x00..=0xC9) have non-"unknown" mnemonics.
        for op in 0x00u8..=0xC9u8 {
            assert_ne!(opcode_mnemonic(op), "unknown", "missing mnemonic for {op:#04x}");
        }
    }

    #[test]
    fn parses_complex_annotation_elements_and_mutf8() {
        // Test descriptor helpers
        let desc = "(IJLjava/lang/String;[D[[Lcom/Foo;)Z";
        assert_eq!(
            parse_descriptor_param_types(desc),
            vec!["I", "J", "Ljava/lang/String;", "[D", "[[Lcom/Foo;"]
        );
        assert_eq!(descriptor_param_count(desc), 5);
        assert_eq!(descriptor_param_slots(desc), 6);
        assert_eq!(descriptor_return_type(desc), "Z");

        // Test MUTF-8 embedded null (0xC0 0x80)
        assert_eq!(decode_mutf8(b"a\xC0\x80b").as_ref(), "a\0b");

        // Test complex element_value tags (e, c, @, [, Z, J, B, C, F, D)
        let mut b = ClassBuilder::new("com/example/Ann");
        let bool_idx = b.add_integer(1);
        let char_idx = b.add_integer(b'A' as i32);
        let enum_ty = b.add_utf8("Ljava/lang/annotation/RetentionPolicy;");
        let enum_val = b.add_utf8("RUNTIME");
        let cls_desc = b.add_utf8("Ljava/lang/String;");
        let nested_desc = b.add_utf8("Lcom/example/Inner;");
        let ann_desc = b.add_utf8("Lcom/example/Outer;");
        let k_bool = b.add_utf8("flag");
        let k_char = b.add_utf8("ch");
        let k_enum = b.add_utf8("policy");
        let k_cls = b.add_utf8("cls");
        let k_nested = b.add_utf8("inner");
        let k_arr = b.add_utf8("arr");
        let s_item = b.add_utf8("item");

        let mut payload = Vec::new();
        payload.extend_from_slice(&1u16.to_be_bytes()); // num_annotations = 1
        payload.extend_from_slice(&ann_desc.to_be_bytes());
        payload.extend_from_slice(&6u16.to_be_bytes()); // 6 elements

        // flag = Z
        payload.extend_from_slice(&k_bool.to_be_bytes());
        payload.push(b'Z');
        payload.extend_from_slice(&bool_idx.to_be_bytes());
        // ch = C
        payload.extend_from_slice(&k_char.to_be_bytes());
        payload.push(b'C');
        payload.extend_from_slice(&char_idx.to_be_bytes());
        // policy = e
        payload.extend_from_slice(&k_enum.to_be_bytes());
        payload.push(b'e');
        payload.extend_from_slice(&enum_ty.to_be_bytes());
        payload.extend_from_slice(&enum_val.to_be_bytes());
        // cls = c
        payload.extend_from_slice(&k_cls.to_be_bytes());
        payload.push(b'c');
        payload.extend_from_slice(&cls_desc.to_be_bytes());
        // inner = @
        payload.extend_from_slice(&k_nested.to_be_bytes());
        payload.push(b'@');
        payload.extend_from_slice(&nested_desc.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        // arr = [s]
        payload.extend_from_slice(&k_arr.to_be_bytes());
        payload.push(b'[');
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(b's');
        payload.extend_from_slice(&s_item.to_be_bytes());

        // Build minimal CP via ClassBuilder just to get a valid ConstantPool
        let class_bytes = b.build();
        let parsed = parse_class(&class_bytes).unwrap();
        let anns = parse_annotations_attr(&payload, &parsed.cp, false).unwrap();
        assert_eq!(anns.len(), 1);
        assert!(!anns[0].visible);
        assert_eq!(
            anns[0].elements,
            vec![
                ("flag".to_string(), "true".to_string()),
                ("ch".to_string(), "A".to_string()),
                (
                    "policy".to_string(),
                    "Ljava/lang/annotation/RetentionPolicy;.RUNTIME".to_string()
                ),
                ("cls".to_string(), "Ljava/lang/String;".to_string()),
                ("inner".to_string(), "@Lcom/example/Inner;".to_string()),
                ("arr".to_string(), "[item]".to_string()),
            ]
        );
    }

    #[test]
    fn rejects_unsupported_versions_and_bad_magic() {
        let mut bad_magic = vec![0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 65];
        assert!(parse_class(&bad_magic).is_err());

        bad_magic[0..4].copy_from_slice(&CLASSFILE_MAGIC.to_be_bytes());
        bad_magic[6..8].copy_from_slice(&44u16.to_be_bytes());
        assert!(parse_class(&bad_magic).is_err());

        let mut old_builder = ClassBuilder::new("com/example/Old");
        old_builder.version(44, 0);
        let err = parse_class(&old_builder.build()).unwrap_err().to_string();
        assert!(err.contains("major version"), "{err}");
    }

    #[test]
    fn tolerates_java_26_plus_major_versions() {
        for major in [70u16, 71u16, 72u16, 80u16] {
            let mut b = ClassBuilder::new("com/example/FutureJdk");
            b.version(major, 0);
            let bytes = b.build();
            let cv = parse_class(&bytes).expect("Java 26+ classfile should parse");
            assert_eq!(cv.major_version, major);
            assert_eq!(cv.this_class, "com/example/FutureJdk");
        }
    }

    #[test]
    fn parses_nest_record_and_permitted_subclasses_attributes() {
        let mut outer = ClassBuilder::new("com/example/Outer");
        outer
            .version(70, 0)
            .add_nest_member("com/example/Outer$Inner")
            .add_nest_member("com/example/Outer$Helper")
            .add_permitted_subclass("com/example/Outer$Inner")
            .add_permitted_subclass("com/example/Outer$Leaf");
        let outer_bytes = outer.build();
        let outer_cv = parse_class(&outer_bytes).unwrap();
        assert_eq!(outer_cv.nest_host, None);
        assert_eq!(
            outer_cv.nest_members,
            vec![
                Cow::Borrowed("com/example/Outer$Inner"),
                Cow::Borrowed("com/example/Outer$Helper"),
            ]
        );
        assert_eq!(
            outer_cv.permitted_subclasses,
            vec![
                Cow::Borrowed("com/example/Outer$Inner"),
                Cow::Borrowed("com/example/Outer$Leaf"),
            ]
        );

        let mut rec = ClassBuilder::new("com/example/Point");
        rec.version(71, 0)
            .super_class(Some("java/lang/Record"))
            .set_nest_host("com/example/Outer")
            .add_record_component(
                "x",
                "I",
                vec![AnnotationInfo {
                    descriptor: "Lcom/example/NonNull;".to_string(),
                    visible: true,
                    elements: vec![],
                }],
            )
            .add_record_component(
                "label",
                "Ljava/lang/String;",
                vec![AnnotationInfo {
                    descriptor: "Lcom/example/InternalTag;".to_string(),
                    visible: false,
                    elements: vec![("note".to_string(), "ok".to_string())],
                }],
            );
        let rec_bytes = rec.build();
        let rec_cv = parse_class(&rec_bytes).unwrap();
        assert_eq!(rec_cv.nest_host.as_deref(), Some("com/example/Outer"));
        assert!(rec_cv.nest_members.is_empty());
        assert!(rec_cv.permitted_subclasses.is_empty());
        assert_eq!(rec_cv.record_components.len(), 2);
        assert_eq!(rec_cv.record_components[0].name, "x");
        assert_eq!(rec_cv.record_components[0].descriptor, "I");
        assert_eq!(rec_cv.record_components[0].annotations.len(), 1);
        assert!(rec_cv.record_components[0].annotations[0].visible);
        assert_eq!(
            rec_cv.record_components[0].annotations[0].descriptor,
            "Lcom/example/NonNull;"
        );
        assert_eq!(rec_cv.record_components[1].name, "label");
        assert_eq!(rec_cv.record_components[1].descriptor, "Ljava/lang/String;");
        assert_eq!(rec_cv.record_components[1].annotations.len(), 1);
        assert!(!rec_cv.record_components[1].annotations[0].visible);
        assert_eq!(
            rec_cv.record_components[1].annotations[0].elements,
            vec![("note".to_string(), "ok".to_string())]
        );
    }
}
