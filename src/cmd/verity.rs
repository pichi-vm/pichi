// SPDX-FileCopyrightText: Advanced Micro Devices, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Carapace formatting policy around devmap's streaming dm-verity formatter.

#[cfg(test)]
use std::io::Cursor;
use std::io::{self, Read, Seek, Write};
use std::num::NonZero;

use devmap_core::{BlockSize, Geometry};
use devmap_verity::{Algorithm, Format as _, HashType, Header, Parameters, Salt};

/// Parameters used when producing SHA-256 format-1 carapaces.
#[derive(Debug, Clone)]
pub(crate) struct VerityParams {
    pub data_block_size: u32,
    pub hash_block_size: u32,
    pub salt: Vec<u8>,
    pub uuid: [u8; 16],
}

/// In-memory convenience output for callers that already hold the data.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct VerityOutput {
    pub blob: Vec<u8>,
    pub root_hash: [u8; 32],
}

impl VerityParams {
    /// Derive a header from a known COW byte length.
    pub(super) fn header(&self, data_size: u64) -> io::Result<Header> {
        let block_size = NonZero::new(self.data_block_size).ok_or(io::ErrorKind::InvalidInput)?;
        let block_size = u64::from(block_size.get());
        if !data_size.is_multiple_of(block_size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scute has a partial data block",
            ));
        }
        self.header_for_blocks(data_size / block_size)
    }

    /// Build a header from its declared `data_blocks` reconstruction input.
    pub(super) fn header_for_blocks(&self, data_blocks: u64) -> io::Result<Header> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid verity geometry or salt",
            )
        };
        let size = NonZero::new(self.data_block_size)
            .and_then(BlockSize::from_bytes)
            .ok_or_else(invalid)?;
        let hash = NonZero::new(self.hash_block_size)
            .and_then(BlockSize::from_bytes)
            .ok_or_else(invalid)?;
        let count = NonZero::new(data_blocks).ok_or_else(invalid)?;
        Ok(Header {
            uuid: self.uuid,
            parameters: Parameters {
                hash_type: HashType::Normal,
                algorithm: Algorithm::Sha256,
                salt: Salt::new(&self.salt).ok_or_else(invalid)?,
                data: Geometry { size, count },
                hash,
            },
        })
    }

    /// Format an in-memory COW; streaming callers should use `format_scute`.
    #[cfg(test)]
    pub(super) fn compute(&self, cow: &[u8]) -> io::Result<VerityOutput> {
        let mut output = Cursor::new(Vec::new());
        let size = cow.len() as u64;
        let root_hash = self.header(size)?.format_scute(cow, &mut output)?;
        Ok(VerityOutput {
            blob: output.into_inner(),
            root_hash,
        })
    }
}

/// Format exactly the declared number of data blocks and require end of input.
pub(crate) trait VerityFormat {
    fn format_scute<R: Read, W: Write + Seek>(self, data: R, hash: W) -> io::Result<[u8; 32]>;
}

impl VerityFormat for Header {
    fn format_scute<R: Read, W: Write + Seek>(self, mut data: R, hash: W) -> io::Result<[u8; 32]> {
        let root = self.format(&mut data, hash)?;
        // devmap reads exactly the declared extent. Require EOF on the decoded stream.
        if data.read(&mut [0])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "data exceeds declared scute blocks",
            ));
        }
        root.as_ref().try_into().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "carapace root must be 32 bytes",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> VerityParams {
        VerityParams {
            data_block_size: 4096,
            hash_block_size: 4096,
            salt: vec![0; 32],
            uuid: [0; 16],
        }
    }

    #[test]
    fn raw_scutes_require_complete_blocks() {
        let p = params();
        for size in [0, 4095, 4097] {
            assert!(p.header(size).is_err());
        }
        assert_eq!(p.header(8192).unwrap().parameters.data.count.get(), 2);
    }

    #[test]
    fn declared_blocks_require_exact_decoded_length() {
        let p = params();
        for blocks in [1, 2] {
            for length in [0, 1, 4095, 4096, 4097, 8191, 8192, 8193] {
                let data = vec![0x5a; length];
                let result = p
                    .header_for_blocks(blocks)
                    .unwrap()
                    .format_scute(data.as_slice(), Cursor::new(Vec::new()));
                assert_eq!(
                    result.is_ok(),
                    length as u64 == blocks * 4096,
                    "blocks={blocks}, bytes={length}"
                );
            }
        }
        assert!(p.header_for_blocks(0).is_err());
        assert!(
            p.header_for_blocks(u64::MAX)
                .unwrap()
                .format_scute(&b"x"[..], Cursor::new(Vec::new()))
                .is_err()
        );
    }

    #[test]
    fn matches_veritysetup_including_single_data_block() {
        use sha2::{Digest as _, Sha256};

        // References from veritysetup 2.8.8, with data filled with 0x5a:
        // veritysetup format --format=1 --hash=sha256 --data-block-size=4096
        //   --hash-block-size=4096 --uuid=00000000-0000-0000-0000-000000000000
        //   --salt=<64 zero hex digits> data hash
        // Compare the root and SHA-256 of the entire hash file on every host,
        // including hosts where veritysetup cannot run.
        for (blocks, root, blob_sha256) in [
            (
                1,
                "0ecd152e0678bd6a24c4b752f6e6064547175b143fbd7057a95267e12abf16c1",
                "38369acb3def6df515ba26a2ca670baefd0b03e316ad8142333c8b8d347a9782",
            ),
            (
                2,
                "5d10312f31710534c00115205b2647cd4ef57fbcb1186095f4574094bbfc62fc",
                "7c0c806e706eaa3fa5e9ea28b67edfafc60c2042d51f0a99c2e8711742426f01",
            ),
            (
                128,
                "7db6b588ccee2515a070c54f4c8199a4e8a043e2522937e7ee0c1e9a096fd059",
                "552f3e199a58c0b0fbe4c622f9bfa379173fdf42d559d634762ff686268e59cb",
            ),
            (
                129,
                "8aed38a04074125290bdd43e524f6a37d2c5baaee8d2f67faab90bc985db361c",
                "d9cca0200faf892bb169a733028c091d315572f673a5d593bae476bb1d5e76ee",
            ),
        ] {
            let data = vec![0x5a; blocks * 4096];
            let p = params();
            let output = p.compute(&data).unwrap();
            assert_eq!(hex::encode(output.root_hash), root, "{blocks} data blocks");
            assert_eq!(
                hex::encode(Sha256::digest(&output.blob)),
                blob_sha256,
                "{blocks} data blocks"
            );
        }
    }
}
