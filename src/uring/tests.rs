//! The layout of the entries, which needs no kernel, and the thread-ownership of the ring.
//! The operations themselves run against the kernel in `tests/local_ring.rs`.

use std::mem::transmute;

use super::*;

/// The entry as the kernel reads it: 128 bytes. `Entry128` has no padding (its head is the
/// 64-byte `io_uring_sqe` with every byte in a field), so every byte is initialised.
fn bytes(e: Entry128) -> [u8; 128] {
    // SAFETY: both types are 128 bytes (checked by `transmute`) and every byte of `Entry128` is
    // part of a field, so reading it as bytes reads initialised memory.
    unsafe { transmute::<Entry128, [u8; 128]>(e) }
}

#[test]
fn uring_cmd_lays_out_cmd_op_and_the_eighty_command_bytes_as_the_kernel_reads_them() {
    let mut cmd = [0u8; 80];
    for (i, b) in cmd.iter_mut().enumerate() {
        *b = i as u8 + 1;
    }
    let user_data = 0xAABB_CCDD_EEFF_0011u64;
    let e = Entry128::uring_cmd(7, 0x0102_0304, cmd).user_data(user_data);
    let b = bytes(e);
    // IORING_OP_URING_CMD is 46 in the kernel's numbering.
    assert_eq!(b[0], 46);
    assert_eq!(b[1], 0, "no IOSQE flags");
    assert_eq!(&b[2..4], &[0; 2], "no ioprio");
    assert_eq!(&b[4..8], &7i32.to_ne_bytes());
    assert_eq!(&b[8..12], &0x0102_0304u32.to_ne_bytes(), "cmd_op");
    assert_eq!(&b[12..16], &[0; 4], "the padding after cmd_op");
    assert_eq!(&b[16..32], &[0; 16], "addr, len and uring_cmd_flags");
    assert_eq!(&b[32..40], &user_data.to_ne_bytes());
    assert_eq!(&b[40..48], &[0; 8], "buf_index, personality, file_index");
    assert_eq!(&b[48..128], &cmd[..], "the command starts where addr3 does");
}

#[test]
fn uring_cmd_keeps_a_cmd_op_with_every_bit_set() {
    let e = Entry128::uring_cmd(-1, u32::MAX, [0xA5; 80]);
    let b = bytes(e);
    assert_eq!(&b[4..8], &(-1i32).to_ne_bytes());
    assert_eq!(&b[8..12], &[0xFF; 4]);
    assert_eq!(&b[12..16], &[0; 4]);
    assert_eq!(&b[48..128], &[0xA5; 80][..]);
}

#[test]
fn fixed_entries_carry_the_buffer_index_and_the_full_width_fields() {
    let mut byte = 0u8;
    let buf = std::ptr::from_mut(&mut byte);
    let at = 1u64 << 40;
    let (read, write) = (
        Entry::read_fixed(5, buf, u32::MAX, at, u16::MAX),
        Entry::write_fixed(6, buf, 4096, u64::MAX, 3),
    );
    let (r, w) = (read.0.raw(), write.0.raw());
    assert_eq!(r.opcode, 4, "IORING_OP_READ_FIXED");
    assert_eq!(
        (r.fd, r.off, r.len, r.buf_index),
        (5, at, u32::MAX, u16::MAX)
    );
    assert_eq!(r.addr, buf.expose_provenance() as u64);
    assert_eq!(w.opcode, 5, "IORING_OP_WRITE_FIXED");
    assert_eq!((w.fd, w.off, w.len, w.buf_index), (6, u64::MAX, 4096, 3));
}

#[test]
fn a_ring_belongs_to_one_thread() {
    // These items stop compiling if `LocalRing` becomes `Send` or `Sync` (the type annotation
    // turns ambiguous).
    trait AmbiguousIfSend<A> {
        fn some_item() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}

    trait AmbiguousIfSync<A> {
        fn some_item() {}
    }
    impl<T: ?Sized> AmbiguousIfSync<()> for T {}
    impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {}

    let _ = <LocalRing as AmbiguousIfSend<_>>::some_item;
    let _ = <LocalRing as AmbiguousIfSync<_>>::some_item;
}

#[test]
fn the_config_builders_set_one_option_each() {
    let base = LocalRingConfig::new(8);
    assert_eq!((base.entries, base.sqe128, base.cqe32), (8, false, false));
    let wide = base.sqe128(true);
    assert_eq!((wide.entries, wide.sqe128, wide.cqe32), (8, true, false));
    let both = wide.cqe32(true);
    assert_eq!((both.entries, both.sqe128, both.cqe32), (8, true, true));
    assert_eq!(both.sqe128(false).cqe32(false), base);
}

#[test]
fn the_errors_say_what_happened() {
    assert_eq!(SqFull.to_string(), "the submission queue is full");
    assert_eq!(Push128Error::SqFull.to_string(), SqFull.to_string());
    assert_eq!(
        Push128Error::NotSqe128.to_string(),
        "the ring was not made with 128-byte entries"
    );
}
