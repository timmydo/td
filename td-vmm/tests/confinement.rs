//! Pin the raw Linux ABI and the functions that may reach it.
#![allow(clippy::unwrap_used)]
use std::{collections::BTreeSet, fs, path::Path};

#[test]
fn only_the_kvm_module_owns_raw_resources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = BTreeSet::new();
    for item in fs::read_dir(root.join("src")).unwrap() {
        let item = item.unwrap();
        assert!(item.file_type().unwrap().is_file());
        let name = item.file_name().into_string().unwrap();
        let code = fs::read_to_string(item.path()).unwrap();
        let compact: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        for escape in ["#[path", "include!(", "cfg_attr(", "extern\""] {
            assert!(!compact.contains(escape), "{escape} in {name}");
        }
        if name == "kvm.rs" {
            assert_eq!(compact.matches("unsafe{").count(), 4);
            assert_eq!(compact.matches("allow(unsafe_code)").count(), 4);
            for function in ["syscall", "fresh", "bytes"] {
                assert!(compact.contains(&format!("#[allow(unsafe_code)]fn{function}(")));
            }
            assert!(compact.contains(concat!(
                "#[allow(unsafe_code)]pub(super)fnindex(&self,addr:u64)->io::Result<&AtomicU16>{",
                "crate::virtio::checked(self.0.lenasu64,addr,size_of::<AtomicU16>())?;",
                "letat=self.0.address+addrasusize;",
                "if!at.is_multiple_of(align_of::<AtomicU16>()){",
                "returnErr(invalid(\"unalignedvirtqueueindex\"));}",
            )));
            let requests = [
                (
                    "GET_SUPPORTED_CPUID",
                    "0xc008ae05",
                    "kvm",
                    "(&rawmutsupported)asusize",
                ),
                (
                    "SET_CPUID2",
                    "0x4008ae90",
                    "cpu",
                    "(&rawconstsupported)asusize",
                ),
                ("GET_SREGS", "0x8138ae83", "cpu", "(&rawmuts)asusize"),
                (
                    "SET_SREGS",
                    "0x4138ae84",
                    "cpu",
                    "input::<KVM_SET_SREGS,_>(&s)",
                ),
                (
                    "SET_REGS",
                    "0x4090ae82",
                    "cpu",
                    "input::<KVM_SET_REGS,_>(&regs)",
                ),
                ("GET_API_VERSION", "0xae00", "&kvm", "0"),
                ("GET_VCPU_MMAP_SIZE", "0xae04", "&kvm", "0"),
                ("CREATE_VM", "0xae01", "&kvm", "0"),
                ("SET_TSS_ADDR", "0xae47", "&vm", "0xff7fd000"),
                (
                    "SET_IDENTITY_MAP_ADDR",
                    "0x4008ae48",
                    "&vm",
                    "input::<KVM_SET_IDENTITY_MAP_ADDR,_>(&identity)",
                ),
                (
                    "SET_USER_MEMORY_REGION",
                    "0x4020ae46",
                    "&vm",
                    "input::<KVM_SET_USER_MEMORY_REGION,_>(&region)",
                ),
                ("CREATE_IRQCHIP", "0xae60", "&vm", "0"),
                (
                    "CREATE_PIT2",
                    "0x4040ae77",
                    "&vm",
                    "input::<KVM_CREATE_PIT2,_>(&pit)",
                ),
                ("CREATE_VCPU", "0xae41", "&vm", "usize::from(id)"),
                ("RUN", "0xae80", "cpu", "0"),
                (
                    "IRQ_LINE",
                    "0x4008ae61",
                    "vm",
                    "input::<KVM_IRQ_LINE,_>(&irq)",
                ),
            ];
            let compact = compact.replace(",)", ")");
            assert_eq!(compact.matches("ioctl(").count(), 4 + requests.len());
            assert_eq!(compact.matches("constKVM_").count(), requests.len());
            for (name, value, fd, argument) in requests {
                assert!(compact.contains(&format!("constKVM_{name}:usize={value};")));
                let call = format!("ioctl({fd},KVM_{name},{argument})");
                assert_eq!(
                    compact.matches(&call).count(),
                    if name == "SET_USER_MEMORY_REGION" {
                        2
                    } else {
                        1
                    },
                    "{call}"
                );
            }
            assert_eq!(compact.matches("ioctl(vm,KVM_SET_USER_MEMORY_REGION,input::<KVM_SET_USER_MEMORY_REGION,_>(&region))").count(), 2);
            assert_eq!(compact.matches("syscall(").count(), 6);
            assert_eq!(compact.matches("fresh(").count(), 4);
            assert_eq!(compact.matches("Mapping::map(").count(), 2);
            for shape in [
                "syscall(55,[socket.as_raw_fd()asusize,1,3,(&rawmutkind)asusize,(&rawmutlen)asusize,0,])",
                "syscall(16,[file.as_raw_fd()asusize,request,value,0,0,0])",
                "syscall(9,[0,len,3,1,file.as_raw_fd()asusize,0])",
                "fresh(syscall(319,[name.as_ptr()asusize,1,0,0,0,0])?)",
                "syscall(11,[self.address,self.len,0,0,0,0])",
                "letidentity=0xff7fc000u64;",
                "letregion=[3u64,u64::from(old),0,0];",
                "letregion=[3u64,u64::from(new),crate::screen::RESERVATIONasu64,self.vram.0.addressasu64,];",
                concat!(
                    "letlow_end=ram.0.len.min(crate::boot::LOW_LIMIT);",
                    "for(slot,start,length)in[(0,0,low_end),",
                    "(2,crate::boot::HIGH_BASE,ram.0.len.saturating_sub(crate::boot::HIGH_BASE)),]",
                    "{iflength!=0{letregion=[slot,startasu64,lengthasu64,",
                    "ram.0.address.wrapping_add(start)asu64,];",
                    "ioctl(&vm,KVM_SET_USER_MEMORY_REGION,input::<KVM_SET_USER_MEMORY_REGION,_>(&region))?;}}",
                ),
                "letregion=[(2u64<<32)|1,(1u64<<32)-rom.0.lenasu64,rom.0.lenasu64,rom.0.addressasu64,];",
                "Mapping::map(len,&file)",
                "Mapping::map(len,&cpu)",
                "fresh(ioctl(&kvm,KVM_CREATE_VM,0)?)",
                "letcount=acpi.unwrap_or(1);if!(1..=crate::MAX_CPUS).contains(&count){returnErr(invalid(\"invalidCPUcount\"));}",
                concat!(
                    "letmutcpus:[Option<File>;crate::MAX_CPUSasusize]=std::array::from_fn(|_|None);",
                    "foridin0..count{letslot=cpus.get_mut(usize::from(id))",
                    ".ok_or_else(||invalid(\"toomanyCPUs\"))?;",
                    "letcpu=fresh(ioctl(&vm,KVM_CREATE_VCPU,usize::from(id))?)?;",
                    "set_cpu(&kvm,&cpu,&boot,id,count)?;*slot=Some(cpu);}",
                ),
                "std::slice::from_raw_parts_mut(with_exposed_provenance_mut(self.address),self.len)",
                "AtomicU16::from_ptr(with_exposed_provenance_mut(at))",
            ] {
                assert!(compact.contains(shape), "{shape}");
            }
            assert_eq!(compact.matches("from_raw_fd(").count(), 1);
            assert_eq!(compact.matches("from_raw_parts_mut(").count(), 1);
            assert_eq!(compact.matches("exposed_provenance").count(), 3);
            assert_eq!(compact.matches("from_ptr(").count(), 1);
        } else {
            assert!(!compact.contains("unsafe{") && !compact.contains("allow(unsafe_code)"));
        }
        // Before the unit tests: the rings alone take an index, and nothing
        // resizes the file under the mapping it points into.
        let (shipped, _) = compact.split_once("modtests{").unwrap_or((&compact, ""));
        let indices = if name == "virtio.rs" { 2 } else { 0 };
        assert_eq!(shipped.matches(".index(").count(), indices, "{name}");
        assert!(!shipped.contains("::index("), "{name}");
        let resizes = usize::from(name == "kvm.rs");
        assert_eq!(shipped.matches("set_len(").count(), resizes, "{name}");
        if name == "virtio.rs" {
            // Positioned I/O can tear an index the other side is reading.
            for index in [
                "letposted=mem.index(avail+2)?;letpublished=mem.index(used+2)?;",
                "letend=posted.load(Ordering::Acquire);",
                "published.store(self.used,Ordering::Release);",
            ] {
                assert_eq!(compact.matches(index).count(), 1, "{index}");
            }
        }
        if name == "main.rs" {
            // kvm.rs sizes its vCPU table and CREATE_VCPU loop by this.
            assert!(compact.contains("pub(crate)constMAX_CPUS:u8=64;"));
        }
        sources.insert(name);
    }
    assert_eq!(
        sources,
        [
            "acpi.rs",
            "ahci.rs",
            "block.rs",
            "boot.rs",
            "disk_health.rs",
            "endpoint.rs",
            "firmware.rs",
            "keyboard.rs",
            "kvm.rs",
            "main.rs",
            "modern.rs",
            "network.rs",
            "nvme.rs",
            "optical.rs",
            "pcie.rs",
            "pointer.rs",
            "rtc.rs",
            "screen.rs",
            "serial.rs",
            "sound.rs",
            "tis.rs",
            "tpm.rs",
            "usb_storage.rs",
            "user_net.rs",
            "user_tcp.rs",
            "vbe.rs",
            "virtio.rs",
            "vm_port.rs",
            "xhci.rs"
        ]
        .map(String::from)
        .into()
    );
}
