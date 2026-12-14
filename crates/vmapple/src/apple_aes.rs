//! Synchronous S8000 AES subset used by the VirtualMac boot path.
//! Key slots 1..3 reproduce the reference VM's synthetic keys only.
use aes::{
    Aes128, Aes192, Aes256,
    cipher::{BlockDecrypt, BlockEncrypt, KeyInit},
};
use anyhow::{Result, bail, ensure};
use hypervisor::{IoOperation, Vm, kvm::KvmVm};
use vm_memory::{GuestAddress, GuestMemory};

#[derive(Default)]
pub struct Engine {
    fifo: Vec<u32>,
    keys: [Vec<u8>; 2],
    iv: [[u8; 16]; 4],
    encrypt: bool,
    cbc: bool,
    status: u32,
    enable: u32,
    watermark: u32,
    flag: u32,
}

impl Engine {
    pub fn access(&mut self, vm: &KvmVm, reg: u64, op: IoOperation<'_>) -> Result<()> {
        let active = self.status & self.enable != 0;
        match op {
            IoOperation::Read(bytes) => {
                let value = match reg {
                    0xc => 0x3f80,
                    0x18 => self.status,
                    0x1c => self.enable,
                    0x20 => self.watermark,
                    0x24 => 2,
                    0x30 => self.flag,
                    _ => bail!("unknown AES register read {reg:#x}"),
                };
                ensure!(bytes.len() == 4, "expected 32-bit AES read");
                bytes.copy_from_slice(&value.to_le_bytes());
            }
            IoOperation::Write(bytes) => {
                ensure!(matches!(bytes.len(), 4 | 8), "expected AES word or pair");
                for (i, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
                    let value = u32::from_le_bytes(*word);
                    match reg + 4 * i as u64 {
                        0x8 => {} // run control, synchronous operation
                        0x18 => self.status &= !value,
                        0x1c => self.enable = value,
                        0x20 => self.watermark = value,
                        0x200 => self.push(vm.get_memory(), value)?,
                        offset => bail!("unknown AES register write {offset:#x}"),
                    }
                }
            }
        }
        let level = self.status & self.enable != 0;
        if level != active {
            crate::kvm::spi(vm, 0x12, level)?;
        }
        Ok(())
    }

    fn push(&mut self, mem: &GuestMemory, value: u32) -> Result<()> {
        self.fifo.push(value);
        let cmd = self.fifo[0];
        let opcode = cmd >> 28;
        let select = (cmd >> 24) & 7;
        let count = match opcode {
            1 if select != 0 => 1,
            1 => match (cmd >> 22) & 3 {
                0 => 5,
                1 => 7,
                2 => 9,
                _ => bail!("unsupported AES key size"),
            },
            2 => 5,
            5 => 4,
            6 => 2,
            8 => 1,
            _ => bail!("unknown AES opcode {opcode:#x}"),
        };
        if self.fifo.len() < count {
            return Ok(());
        }
        let key_slot = ((cmd >> 27) & 1) as usize;
        let iv_slot = ((cmd >> 26) & 3) as usize;
        match opcode {
            1 => {
                self.encrypt = cmd & (1 << 20) != 0;
                self.cbc = match (cmd >> 16) & 3 {
                    0 => false,
                    1 => true,
                    _ => bail!("unsupported AES mode"),
                };
                self.keys[key_slot] = match select {
                    0 => self.fifo[1..]
                        .iter()
                        .flat_map(|v| v.to_le_bytes())
                        .collect(),
                    1..=3 => {
                        let mut key = vec![0; 32];
                        key[0] = select as u8;
                        key
                    }
                    _ => bail!("unsupported VM key slot {select}"),
                };
            }
            2 => {
                for (part, word) in self.iv[iv_slot]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(&self.fifo[1..])
                {
                    part.copy_from_slice(&word.to_le_bytes());
                }
            }
            5 => {
                let len = (cmd & 0xff_ffff) as usize;
                ensure!(len.is_multiple_of(16), "partial AES block");
                let hi = self.fifo[1] as u64;
                let src = ((hi >> 16) << 32) | u64::from(self.fifo[2]);
                let dst = ((hi & 0xffff) << 32) | u64::from(self.fifo[3]);
                let mut data = vec![0; len];
                mem.read_exact_at_addr(&mut data, GuestAddress(src))?;
                let key = &self.keys[key_slot];
                let iv = self.cbc.then_some(self.iv[((cmd >> 25) & 3) as usize]);
                match key.len() {
                    16 => crypt(
                        &Aes128::new_from_slice(key).unwrap(),
                        self.encrypt,
                        iv,
                        &mut data,
                    ),
                    24 => crypt(
                        &Aes192::new_from_slice(key).unwrap(),
                        self.encrypt,
                        iv,
                        &mut data,
                    ),
                    32 => crypt(
                        &Aes256::new_from_slice(key).unwrap(),
                        self.encrypt,
                        iv,
                        &mut data,
                    ),
                    _ => bail!("missing AES key"),
                }
                mem.write_all_at_addr(&data, GuestAddress(dst))?;
            }
            6 => {
                let dst = (u64::from(cmd & 0xff) << 32) | u64::from(self.fifo[1]);
                mem.write_all_at_addr(&self.iv[iv_slot], GuestAddress(dst))?;
            }
            8 => {
                self.flag = cmd & 0xff;
                if cmd & (1 << 27) != 0 {
                    self.status |= 1 << 5;
                }
            }
            _ => unreachable!(),
        }
        self.fifo.clear();
        Ok(())
    }
}

fn crypt<C: BlockEncrypt + BlockDecrypt<BlockSize = aes::cipher::consts::U16>>(
    cipher: &C,
    encrypt: bool,
    mut iv: Option<[u8; 16]>,
    data: &mut [u8],
) {
    for block in data.as_chunks_mut::<16>().0 {
        if encrypt {
            if let Some(prev) = iv {
                for (b, p) in block.iter_mut().zip(prev) {
                    *b ^= p;
                }
            }
            cipher.encrypt_block((&mut block[..]).into());
            if let Some(prev) = iv.as_mut() {
                prev.copy_from_slice(block);
            }
        } else {
            let input = *block;
            cipher.decrypt_block((&mut block[..]).into());
            if let Some(prev) = iv {
                for (b, p) in block.iter_mut().zip(prev) {
                    *b ^= p;
                }
                iv = Some(input);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kvm::RAM;

    #[test]
    fn fifo_aes128_cbc_across_two_blocks() -> Result<()> {
        let mem = GuestMemory::new(&[(GuestAddress(RAM), 0x10000)])?;
        let mut aes = Engine::default();
        let plain = [
            0x6bc1bee22e409f96e93d7e117393172au128.to_be_bytes(),
            0xae2d8a571e03ac9c9eb76fac45af8e51u128.to_be_bytes(),
        ];
        let encrypted = [
            0x7649abac8119b246cee98e9b12e9197du128.to_be_bytes(),
            0x5086cb9b507219ee95db113a917678b2u128.to_be_bytes(),
        ];
        mem.write_all_at_addr(plain.as_flattened(), GuestAddress(RAM))?;
        for (key_cmd, src, dst, expect) in [
            (0x1011_0000, 0, 32, encrypted),
            (0x1001_0000, 32, 64, plain),
        ] {
            aes.push(&mem, key_cmd)?;
            for word in 0x2b7e151628aed2a6abf7158809cf4f3cu128
                .to_be_bytes()
                .as_chunks::<4>()
                .0
            {
                aes.push(&mem, u32::from_le_bytes(*word))?;
            }
            for word in [
                0x2000_0000,
                0x03020100,
                0x07060504,
                0x0b0a0908,
                0x0f0e0d0c,
                0x5000_0020,
                0x0001_0001,
                src,
                dst,
                0x8800_0042,
            ] {
                aes.push(&mem, word)?;
            }
            let mut result = [0; 32];
            mem.read_exact_at_addr(&mut result, GuestAddress(RAM + u64::from(dst)))?;
            assert_eq!(result, expect.as_flattened());
            assert_eq!(aes.status, 1 << 5);
            assert_eq!(aes.flag, 0x42);
        }
        Ok(())
    }
}
