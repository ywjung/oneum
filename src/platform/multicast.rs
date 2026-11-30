//! Sending to a multicast group on every network the device is on: the system sends
//! a multicast datagram out of one interface only (the one its routes pick: a VPN, a
//! virtual machine's bridge, a phone's mobile data), and a search for media servers
//! sent there finds none on the Wi-Fi.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};

/// The IPv4 addresses of the interfaces that are up, can send multicast and are
/// not this device's own loopback: one for each network the device is on. Only
/// addresses of home and local networks (private ranges, link-local). Empty where
/// they cannot be listed.
pub fn local_networks() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    for address in interface_addresses() {
        let local = address.is_private() || address.is_link_local();
        if local && !address.is_loopback() && !found.contains(&address) {
            found.push(address);
        }
    }
    found
}

/// Has what `socket` sends to a multicast group go out of the interface that has
/// `address`.
pub fn send_from(socket: &UdpSocket, address: Ipv4Addr) -> io::Result<()> {
    set_multicast_interface(socket, address)
}

#[cfg(unix)]
fn interface_addresses() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a list it allocated, read here and given
    // back with freeifaddrs; every pointer in it is checked before it is followed.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut at = list;
        while let Some(entry) = at.as_ref() {
            let flags = entry.ifa_flags as libc::c_int;
            let wanted = flags & libc::IFF_UP != 0
                && flags & libc::IFF_MULTICAST != 0
                && flags & libc::IFF_LOOPBACK == 0;
            if wanted
                && let Some(address) = entry.ifa_addr.as_ref()
                && libc::c_int::from(address.sa_family) == libc::AF_INET
            {
                let inet = &*(entry.ifa_addr as *const libc::sockaddr_in);
                found.push(Ipv4Addr::from(u32::from_be(inet.sin_addr.s_addr)));
            }
            at = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(unix)]
fn set_multicast_interface(socket: &UdpSocket, address: Ipv4Addr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let interface = libc::in_addr {
        s_addr: u32::from(address).to_be(),
    };
    // SAFETY: the option's value is an `in_addr` that lives across the call, with
    // its size; the descriptor is the socket's own.
    let done = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&raw const interface).cast(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn interface_addresses() -> Vec<Ipv4Addr> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        IP_ADAPTER_NO_MULTICAST,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut found = Vec::new();
    // The list is asked for in a buffer of the size it says it needs (u64s keep it
    // aligned for the structures in it); it may grow between two asks.
    let mut size: u32 = 16 * 1024;
    for _ in 0..3 {
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer is `size` bytes or more, writable and aligned; the
        // system writes the list into it and says how much it needs when it is short.
        let result = unsafe {
            GetAdaptersAddresses(u32::from(AF_INET.0), flags, None, Some(first), &mut size)
        };
        if result == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if result != 0 {
            return found;
        }
        // SAFETY: on success the buffer holds a list of adapters, each with a list
        // of addresses, linked by pointers into the same buffer (or null); the
        // sockaddr of an IPv4 address is a SOCKADDR_IN.
        unsafe {
            let mut adapter = first.cast_const();
            while let Some(entry) = adapter.as_ref() {
                let multicast = entry.Anonymous2.Flags & IP_ADAPTER_NO_MULTICAST == 0;
                if entry.OperStatus == IfOperStatusUp
                    && entry.IfType != IF_TYPE_SOFTWARE_LOOPBACK
                    && multicast
                {
                    let mut unicast = entry.FirstUnicastAddress.cast_const();
                    while let Some(address) = unicast.as_ref() {
                        let sockaddr = address.Address.lpSockaddr;
                        if let Some(raw) = sockaddr.as_ref()
                            && raw.sa_family == AF_INET
                        {
                            let inet = &*(sockaddr.cast::<SOCKADDR_IN>());
                            found.push(Ipv4Addr::from(u32::from_be(inet.sin_addr.S_un.S_addr)));
                        }
                        unicast = address.Next;
                    }
                }
                adapter = entry.Next;
            }
        }
        break;
    }
    found
}

#[cfg(windows)]
fn set_multicast_interface(socket: &UdpSocket, address: Ipv4Addr) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{IP_MULTICAST_IF, IPPROTO_IP, SOCKET, setsockopt};
    // (The address in network order, as a DWORD.)
    let value = u32::from(address).to_be().to_ne_bytes();
    // SAFETY: a plain option set on the socket's own handle, with a value of the
    // size the option takes.
    let done = unsafe {
        setsockopt(
            SOCKET(socket.as_raw_socket() as usize),
            IPPROTO_IP.0,
            IP_MULTICAST_IF,
            Some(&value),
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The networks are listed without this device's own loopback, and the socket
    /// takes each of them as the one to send from.
    #[test]
    fn each_network_can_be_sent_from() {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        for address in local_networks() {
            assert!(!address.is_loopback());
            send_from(&socket, address).unwrap();
        }
    }
}
