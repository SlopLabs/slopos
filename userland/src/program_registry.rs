#[derive(Clone, Copy)]
pub struct ProgramSpec {
    pub name: &'static str,
    pub path: &'static str,
    pub desc: &'static str,
}

const PROGRAM_REGISTRY: &[ProgramSpec] = &[
    ProgramSpec {
        name: "keymap",
        path: "/bin/keymap",
        desc: "Query or switch the keyboard layout",
    },
    ProgramSpec {
        name: "roulette",
        path: "/bin/roulette",
        desc: "Spin the Wheel of Fate",
    },
    ProgramSpec {
        name: "halt",
        path: "/bin/halt",
        desc: "Halt or reboot the machine",
    },
    ProgramSpec {
        name: "session",
        path: "/bin/session",
        desc: "End the desktop session and start it again",
    },
    ProgramSpec {
        name: "users",
        path: "/bin/users",
        desc: "List the people this computer knows, and add or change them",
    },
    ProgramSpec {
        name: "priv",
        path: "/bin/priv",
        desc: "Run a command holding power over the machine's settings, as you",
    },
    ProgramSpec {
        name: "bootctl",
        path: "/bin/bootctl",
        desc: "Install a kernel into a boot slot and choose what boots",
    },
    ProgramSpec {
        name: "installer",
        path: "/bin/installer",
        desc: "Install SlopOS onto a disk from the live medium",
    },
    ProgramSpec {
        name: "installer-ui",
        path: "/bin/installer-ui",
        desc: "Install SlopOS onto a disk from the live medium, in a window",
    },
    ProgramSpec {
        name: "sysmon",
        path: "/bin/sysmon",
        desc: "System Monitor",
    },
    ProgramSpec {
        name: "settings",
        path: "/bin/settings",
        desc: "Settings",
    },
    ProgramSpec {
        name: "nmap",
        path: "/bin/nmap",
        desc: "Scan network for hosts",
    },
    ProgramSpec {
        name: "ip",
        path: "/bin/ip",
        desc: "Show and configure networking",
    },
    ProgramSpec {
        name: "netctl",
        path: "/bin/netctl",
        desc: "Show and change the network settings kept for every start",
    },
    ProgramSpec {
        name: "prefs",
        path: "/bin/prefs",
        desc: "Show and change your preferences: background, clock and keyboard",
    },
    ProgramSpec {
        name: "ss",
        path: "/bin/ss",
        desc: "Show socket statistics",
    },
    ProgramSpec {
        name: "cpufreq",
        path: "/bin/cpufreq",
        desc: "Show CPU frequency and core types; set the HWP policy",
    },
    ProgramSpec {
        name: "kconsole",
        path: "/bin/kconsole",
        desc: "Run the diagnostic console's informational commands",
    },
    ProgramSpec {
        name: "diskrepair",
        path: "/bin/diskrepair",
        desc: "Repair the disk this start left out, once an administrator allows it",
    },
    ProgramSpec {
        name: "endtask",
        path: "/bin/endtask",
        desc: "End another user's task, once an administrator allows it",
    },
    ProgramSpec {
        name: "prof",
        path: "/bin/prof",
        desc: "Start, stop or report the kernel's sampling profiler",
    },
    // Aliases below: the shell passes the typed name through as `argv[0]`, so
    // one binary renders whichever name was asked for. A canonical entry must
    // precede its aliases — `resolve_program_path` returns the first match, so
    // a lookup by path never reports an alias.
    ProgramSpec {
        name: "netstat",
        path: "/bin/ss",
        desc: "Show sockets, routes and interface counters",
    },
    ProgramSpec {
        name: "ifconfig",
        path: "/bin/ip",
        desc: "Show network configuration (alias for `ip addr`)",
    },
    ProgramSpec {
        name: "nc",
        path: "/bin/nc",
        desc: "Network Swiss army knife",
    },
    ProgramSpec {
        name: "curl",
        path: "/bin/curl",
        desc: "Transfer data from URLs",
    },
    ProgramSpec {
        name: "ping",
        path: "/bin/ping",
        desc: "Send ICMP ECHO_REQUEST to network hosts",
    },
];

fn trim_nul_bytes(text: &str) -> &str {
    text.split('\0').next().unwrap_or(text)
}

pub fn resolve_program(name: &str) -> Option<&'static ProgramSpec> {
    let requested = trim_nul_bytes(name);
    PROGRAM_REGISTRY
        .iter()
        .find(|spec| trim_nul_bytes(spec.name) == requested)
}

pub fn resolve_program_path(path: &str) -> Option<&'static ProgramSpec> {
    let requested = trim_nul_bytes(path);
    PROGRAM_REGISTRY
        .iter()
        .find(|spec| trim_nul_bytes(spec.path) == requested)
}

pub fn user_programs() -> impl Iterator<Item = &'static ProgramSpec> {
    PROGRAM_REGISTRY.iter()
}
