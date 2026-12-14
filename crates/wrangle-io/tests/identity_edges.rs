//! describe what should happen and fail on 0.3.0.

use wrangle_io::{same_physical, DeviceSet, PhysicalDevice};

fn net(server: &str, share: &str) -> DeviceSet {
    [PhysicalDevice::Network {
        server: server.into(),
        share: share.into(),
    }]
    .into_iter()
    .collect()
}

fn disk(id: &str, name: &str) -> DeviceSet {
    [PhysicalDevice::Disk {
        id: id.into(),
        bsd_or_kernel_name: name.into(),
        rotational: None,
        removable: None,
    }]
    .into_iter()
    .collect()
}

fn unknown() -> DeviceSet {
    [PhysicalDevice::Unknown {
        hint: "zfs tank/media".into(),
    }]
    .into_iter()
    .collect()
}

#[test]
fn one_nas_under_two_names_is_one_device() {
    // macOS smbfs f_mntfromname for a Finder-sidebar mount vs a
    // Connect-to-Server mount of the same box.
    let bonjour = net("nas._smb._tcp.local", "A");
    let by_ip = net("192.168.1.10", "B");
    let by_dns = net("nas.local", "C");
    assert!(same_physical(&bonjour, &by_ip));
    assert!(same_physical(&by_dns, &by_ip));
}

#[test]
fn unknown_identity_is_never_proof_of_a_separate_disk() {
    assert!(same_physical(&unknown(), &disk("serial:A", "disk4")));
}

#[test]
fn a_share_served_by_this_machine_overlaps_its_disks() {
    // An SMB share from localhost (or a FUSE file system mounted as NFS from
    // it) may be on any local disk.
    assert!(same_physical(
        &net("localhost", "RAID"),
        &disk("serial:A", "disk4")
    ));
    // A remote server is not one of this machine's disks.
    assert!(!same_physical(
        &net("192.0.2.10", "RAID"),
        &disk("serial:A", "disk4")
    ));
}
