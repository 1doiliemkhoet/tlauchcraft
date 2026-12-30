use std::fmt;

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum ProcessState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Crashed,
    OomDetected,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum ServerEvent {
    StateChanged {
        from: ProcessState,
        to: ProcessState,
    },
    Output {
        stream: OutputStream,
        line: String,
    },
    Ready,
    Crashed {
        exit_code: Option<i32>,
    },
    OutOfMemory {
        line: String,
    },
    Stopped {
        forced: bool,
        exit_code: Option<i32>,
    },
    ForceKilled {
        exit_code: Option<i32>,
    },
}

impl fmt::Display for ProcessState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Stopped => "Stopped",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Stopping => "Stopping",
            Self::Crashed => "Crashed",
            Self::OomDetected => "OomDetected",
        };
        f.write_str(value)
    }
}

pub(crate) fn is_server_ready(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("done (") && (lower.contains("for help") || lower.contains("!"))
}

pub(crate) fn is_out_of_memory(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    // Player chat is user-controlled output, never a JVM failure signal.
    if lower.contains("[server thread/info]: <")
        || lower.contains("[server thread/warn]: <")
        || lower.contains("[server thread/chat]: <")
    {
        return false;
    }
    lower.contains("outofmemoryerror")
        || lower.contains("java heap space")
        || lower.contains("gc overhead limit exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_ready_and_oom_signatures() {
        assert!(is_server_ready(
            "[Server thread/INFO]: Done (12.345s)! For help, type \"help\""
        ));
        assert!(!is_server_ready("Starting minecraft server version 1.20.1"));
        assert!(is_out_of_memory(
            "java.lang.OutOfMemoryError: Java heap space"
        ));
        assert!(is_out_of_memory("GC overhead limit exceeded"));
        assert!(!is_out_of_memory("Exception in server tick loop"));
        assert!(!is_out_of_memory(
            "[Server thread/INFO]: <Steve> java heap space"
        ));
        assert!(!is_out_of_memory(
            "[Server thread/INFO]: <Alex> java.lang.OutOfMemoryError"
        ));
        assert!(is_out_of_memory(
            "java.lang.OutOfMemoryError: Java heap space"
        ));
    }
}
