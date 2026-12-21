//! Experimental VMApple Mach time conversion, applied to the unpacked Boot KC.
//! The raw Arm counter remains at 1 GHz. Only Darwin 27.3 build 26C62 is supported.

use crate::sha384::sha384;
use alloc::collections::BTreeMap;

// Size and code offsets are for the unpacked 26C62 boot collection.
// Check the complete image before applying any changes.
const COLLECTION_SIZE: usize = 0x4e58000;
const TEXT: core::ops::Range<usize> = 0x2f00000..0x3894d40;
// Unused __TEXT_EXEC padding above the disk-image compatibility routine.
const SPACE: core::ops::Range<usize> = 0x3896300..0x3898000;
const USER_TIMEBASE: usize = 0x30ee3a0;

fn word(kc: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(kc[at..at + 4].try_into().unwrap())
}

fn put(kc: &mut [u8], at: usize, op: u32) {
    kc[at..at + 4].copy_from_slice(&op.to_le_bytes());
}

// All sites and helpers are within one 10 MiB executable segment.
fn branch(at: usize, to: usize) -> u32 {
    0x14000000 | ((to.wrapping_sub(at) >> 2) as u32 & 0x03ffffff)
}

const ISB: u32 = 0xd5033fdf;
const CNTVCT: u32 = 0xd53be040;
const TVAL: u32 = 0xd51be300;

struct Code<'a> {
    kc: &'a mut [u8],
    next: usize,
}

impl Code<'_> {
    fn emit(&mut self, ops: &[u32]) -> Result<(), &'static str> {
        for &op in ops {
            if self.next >= SPACE.end {
                return Err("Mach clock helpers exceed available space");
            }
            put(self.kc, self.next, op);
            self.next += 4;
        }
        Ok(())
    }

    // The raw count starts at zero. Multiplication by 3 fits for 194 years.
    // Registers and NZCV are live across an inline MRS. Only the destination
    // changes. x1 is never a destination or the return register on this build.
    fn read(&mut self, dst: u32) -> Result<(), &'static str> {
        if dst == 1 || dst == 31 {
            return Err("unexpected counter register");
        }
        self.emit(&[
            0xf81f0fe1, // str x1, [sp, #-16]!
            ISB,
            CNTVCT | dst,
            0xd2800fa1,                                  // mov x1, #125
            0x8b000400 | (dst << 16) | (dst << 5) | dst, // add dst, dst, dst, lsl #1
            0x9ac10800 | (dst << 5) | dst,               // udiv dst, dst, x1
            0xf84107e1,                                  // ldr x1, [sp], #16
        ])
    }

    // XNU has already bounded these four writes to positive 32-bit delays.
    // Convert an absolute Mach deadline back to the first raw tick that
    // reaches it. Rounding a relative interval would lose the current phase.
    // CVAL also avoids TVAL's signed 32-bit limit (2.147 s at 1 GHz).
    fn arm(&mut self, src: u32) -> Result<(), &'static str> {
        if !matches!(src, 0 | 19) {
            return Err("unexpected decrementer register");
        }
        self.emit(&[
            0xa9bf47f0, // stp x16, x17, [sp, #-16]!
            ISB,
            CNTVCT | 16,
            0xd2800fb1,               // mov x17, #125
            0x8b100610,               // add x16, x16, x16, lsl #1
            0x9ad10a10,               // udiv x16, x16, x17
            0x8b204210 | (src << 16), // add x16, x16, src, uxtw
            0x9b117e10,               // mul x16, x16, x17
            0x91000a10,               // add x16, x16, #2
            0xd2800071,               // mov x17, #3
            0x9ad10a10,               // udiv x16, x16, x17
            0xd51be350,               // msr cntv_cval_el0, x16
            0xa8c147f0,               // ldp x16, x17, [sp], #16
        ])
    }
}

pub(crate) fn apply(kc: &mut [u8]) -> Result<(), &'static str> {
    const DIGEST: [u8; 48] = [
        0x0f, 0xff, 0xd4, 0xf1, 0x13, 0x80, 0x34, 0xbb, 0x9e, 0x34, 0xd6, 0xce, 0x44, 0x19, 0xe2,
        0x2b, 0x8f, 0xed, 0xc5, 0x5c, 0x41, 0xbe, 0x37, 0xb2, 0xe6, 0x22, 0x87, 0x58, 0x2a, 0x2a,
        0xea, 0x5a, 0x4f, 0xae, 0x07, 0xe8, 0xa6, 0xa5, 0x51, 0x49, 0x63, 0xa3, 0x62, 0xad, 0x4a,
        0xb7, 0xa8, 0xf8,
    ];
    if kc.len() != COLLECTION_SIZE || sha384(kc) != DIGEST {
        return Err("Mach 24 MHz requires the 26C62 VMApple boot collection");
    }
    if kc[SPACE].iter().any(|&b| b != 0) {
        return Err("Mach clock helper space in use");
    }
    let mut code = Code {
        kc,
        next: SPACE.start,
    };
    let mut helpers = BTreeMap::new();
    let (mut shared, mut single, mut writes) = (0, 0, 0);
    for at in TEXT.step_by(4) {
        let op = word(code.kc, at);
        let reg = op & 31;
        match op & !31 {
            // XNU also uses discarded reads for ordering. Leave them alone.
            CNTVCT if reg != 31 => {
                let load = word(code.kc, at + 4);
                let tmp = load & 31;
                // The normal Mach read retries if the CPU time offset changes.
                // Reuse the destination of the following LDR for our return
                // address. It is dead until that load, which remains in place.
                if word(code.kc, at - 4) == ISB
                    && load & !1023 == 0xf940cc00
                    && tmp != (load >> 5) & 31
                    && ![1, 31, reg].contains(&tmp)
                {
                    let entry = match helpers.get(&(reg, tmp)) {
                        Some(&pc) => pc,
                        None => {
                            let pc = code.next;
                            code.read(reg)?;
                            code.emit(&[0xd65f0000 | (tmp << 5)])?; // ret tmp
                            helpers.insert((reg, tmp), pc);
                            pc
                        }
                    };
                    put(code.kc, at - 4, 0x10000040 | tmp); // adr tmp, .+8
                    put(code.kc, at, branch(at, entry));
                    shared += 1;
                } else {
                    put(code.kc, at, branch(at, code.next));
                    code.read(reg)?;
                    code.emit(&[branch(code.next, at + 4)])?;
                    single += 1;
                }
            }
            TVAL => {
                put(code.kc, at, branch(at, code.next));
                code.arm(reg)?;
                code.emit(&[branch(code.next, at + 4)])?;
                writes += 1;
            }
            _ => {}
        }
    }
    if (shared, single, writes) != (843, 39, 4) {
        return Err("unexpected Mach clock sites");
    }
    // Publish USER_TIMEBASE_NONE to both commpages. libsystem then requests
    // time from XNU. Keep raw EL0 counter access available to other readers.
    put(code.kc, USER_TIMEBASE, 0x52800008); // mov w8, #0
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_collection_is_unchanged() {
        let mut kc = [0xab; 32];
        assert!(apply(&mut kc).is_err());
        assert_eq!(kc, [0xab; 32]);
    }

    #[test]
    fn helpers_use_the_site_register_and_preserve_scratch() {
        let mut buf = [0; 128];
        let mut code = Code {
            kc: &mut buf,
            next: 0,
        };
        assert!(code.read(1).is_err());
        assert!(code.read(31).is_err());
        code.read(8).unwrap();
        assert_eq!(word(code.kc, 8), CNTVCT | 8);
        assert_eq!(word(code.kc, 16), 0x8b080508); // add x8, x8, x8, lsl #1
        assert_eq!(word(code.kc, 20), 0x9ac10908); // udiv x8, x8, x1
        assert_eq!(code.next, 28);
        assert!(code.arm(16).is_err());
        code.arm(19).unwrap();
        assert_eq!(word(code.kc, 52), 0x8b334210); // add x16, x16, w19, uxtw
        assert_eq!(word(code.kc, 72), 0xd51be350); // msr cntv_cval_el0, x16
        assert_eq!(code.next, 80);
        code.next = SPACE.end;
        assert!(code.arm(0).is_err());
    }

    #[test]
    fn branches_reach_both_ends_of_text() {
        for (pc, target) in [(TEXT.start, SPACE.end - 4), (SPACE.end - 4, TEXT.start)] {
            let b = branch(pc, target);
            assert_eq!(b >> 26, 5);
            let offset = ((b << 6) as i32) >> 4;
            assert_eq!(pc.wrapping_add_signed(offset as isize), target);
        }
    }
}
