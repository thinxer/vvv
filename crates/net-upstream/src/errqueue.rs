//! Linux reports delayed ICMP errors on unconnected UDP sockets through
//! MSG_ERRQUEUE. msg_name identifies the destination, even after later sends.
use super::DatagramError;
use std::{
    io::{self, Error, ErrorKind},
    net::{Ipv4Addr, Ipv6Addr},
    os::fd::AsRawFd,
};
use tokio::net::UdpSocket;

fn option(v4: bool) -> (i32, i32) {
    if v4 {
        (libc::IPPROTO_IP, libc::IP_RECVERR)
    } else {
        (libc::IPPROTO_IPV6, libc::IPV6_RECVERR)
    }
}

pub fn enable(socket: &UdpSocket, v4: bool) -> io::Result<()> {
    let (level, opt) = option(v4);
    let on = 1i32;
    // SAFETY: the borrowed socket and integer remain valid for the syscall.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            opt,
            (&raw const on).cast(),
            size_of_val(&on) as _,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(Error::last_os_error())
    }
}

pub fn read(socket: &UdpSocket) -> io::Result<DatagramError> {
    // SAFETY: zero is valid for these plain C structs. The storage covers
    // either address family, and the words provide cmsghdr alignment.
    let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut control = [0usize; 32];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_name = (&raw mut addr).cast();
    msg.msg_namelen = size_of_val(&addr) as _;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control) as _;
    // SAFETY: msg points into live writable buffers with their exact lengths.
    // No iovec is needed because we already have the guest packet quote.
    if unsafe {
        libc::recvmsg(
            socket.as_raw_fd(),
            &raw mut msg,
            libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
        )
    } < 0
    {
        return Err(Error::last_os_error());
    }
    let len = msg.msg_namelen as usize;
    // SAFETY: sockaddr_storage is aligned and large enough for both layouts.
    // Check the reported length and family before interpreting the bytes.
    let dest = match addr.ss_family as i32 {
        libc::AF_INET if len >= size_of::<libc::sockaddr_in>() => {
            let a = unsafe { &*(&raw const addr).cast::<libc::sockaddr_in>() };
            (
                Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes()),
                u16::from_be(a.sin_port),
            )
                .into()
        }
        libc::AF_INET6 if len >= size_of::<libc::sockaddr_in6>() => {
            let a = unsafe { &*(&raw const addr).cast::<libc::sockaddr_in6>() };
            (
                Ipv6Addr::from(a.sin6_addr.s6_addr),
                u16::from_be(a.sin6_port),
            )
                .into()
        }
        _ => return Err(ErrorKind::InvalidData.into()),
    };
    // Only RECVERR is enabled on this socket.
    // SAFETY: the kernel populated msg and its aligned control buffer. Check
    // bounds and ancillary type before copying the extended error.
    let err = unsafe {
        let first = libc::CMSG_FIRSTHDR(&msg);
        if first.is_null()
            || ((*first).cmsg_level, (*first).cmsg_type)
                != option(addr.ss_family as i32 == libc::AF_INET)
            || (*first).cmsg_len > msg.msg_controllen
            || (*first).cmsg_len < libc::CMSG_LEN(size_of::<libc::sock_extended_err>() as _) as _
        {
            return Err(ErrorKind::InvalidData.into());
        }
        libc::CMSG_DATA(first)
            .cast::<libc::sock_extended_err>()
            .read_unaligned()
    };
    Ok(DatagramError {
        dest,
        error: Error::from_raw_os_error(err.ee_errno as i32),
        local: err.ee_origin == libc::SO_EE_ORIGIN_LOCAL,
        mtu: (err.ee_errno as i32 == libc::EMSGSIZE && err.ee_info > 0).then_some(err.ee_info),
    })
}
