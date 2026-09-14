use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use vac_lp::api_trace::{FORMAT_NAME, FORMAT_VERSION, TraceRecord, TraceSetup, parse_records};

/// An action-only API trace. Solve observations are added by execution.
#[derive(Debug, Clone)]
pub struct ApiProgram {
    records: Vec<TraceRecord>,
}

impl ApiProgram {
    pub fn empty(budget: u64) -> Self {
        Self {
            records: vec![TraceRecord::Header {
                format: FORMAT_NAME.to_owned(),
                version: FORMAT_VERSION,
                setup: TraceSetup::Empty { budget },
                variable_aliases: Default::default(),
                constraint_aliases: Default::default(),
            }],
        }
    }

    pub fn from_records(records: Vec<TraceRecord>) -> Result<Self, String> {
        match records.first() {
            Some(TraceRecord::Header {
                format, version, ..
            }) if format == FORMAT_NAME && *version == FORMAT_VERSION => Ok(Self { records }),
            Some(TraceRecord::Header {
                format, version, ..
            }) => Err(format!(
                "unsupported trace header {format:?} version {version}"
            )),
            _ => Err("API program must begin with a trace header".to_owned()),
        }
    }

    /// Turn certificate collection on in an imported program that never does.
    ///
    /// A minimized fixture usually has it stripped: whatever it reproduces happens
    /// before proof emission, so shrinking drops the call. Left alone, every
    /// mutation of that seed fails the proof oracle for a reason that belongs to the
    /// seed rather than to the solver, which is exactly the noise `is_finding` was
    /// meant to keep out. The generator opens every program this way, so imports
    /// join the same lane.
    pub fn collecting_certificates(self) -> Self {
        if self
            .actions()
            .iter()
            .any(|action| matches!(action, TraceRecord::SetCollectCertificate { .. }))
        {
            return self;
        }
        let mut records = Vec::with_capacity(self.records.len() + 1);
        records.push(self.records[0].clone());
        records.push(TraceRecord::SetCollectCertificate { enabled: true });
        records.extend(self.actions().iter().cloned());
        Self { records }
    }

    pub fn records(&self) -> &[TraceRecord] {
        &self.records
    }

    pub fn actions(&self) -> &[TraceRecord] {
        &self.records[1..]
    }

    pub fn push(&mut self, action: TraceRecord) {
        assert!(
            !matches!(action, TraceRecord::Header { .. }),
            "an API program has exactly one header"
        );
        self.records.push(action);
    }

    /// Write each record and flush it separately. A process failure therefore
    /// leaves every action that began execution in the trace.
    pub fn write_ndjson(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let mut output = BufWriter::new(File::create(path)?);
        for record in &self.records {
            serde_json::to_writer(&mut output, record).map_err(io::Error::other)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        Ok(())
    }

    /// Read a trace in any form `api_trace` replays: NDJSON as a campaign writes
    /// it, or the JSON document [`write_json`](Self::write_json) writes.
    pub fn read(path: impl AsRef<Path>) -> Result<Self, String> {
        let input = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let records = parse_records(&input).map_err(|error| error.to_string())?;
        Self::from_records(records)
    }

    /// Write the trace as one indented JSON document, the `.json` form
    /// `api_trace` also loads. NDJSON is what a campaign writes, because a
    /// process that dies mid-run still leaves every record that was flushed;
    /// this form is for a trace someone is going to read.
    pub fn write_json(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let mut output = BufWriter::new(File::create(path)?);
        let document = serde_json::json!({ "records": &self.records });
        serde_json::to_writer_pretty(&mut output, &document).map_err(io::Error::other)?;
        output.write_all(b"\n")?;
        output.flush()
    }

    pub fn to_ndjson(&self) -> Result<String, serde_json::Error> {
        let mut output = Vec::new();
        for record in &self.records {
            serde_json::to_writer(&mut output, record)?;
            output.push(b'\n');
        }
        Ok(String::from_utf8(output).expect("JSON is UTF-8"))
    }
}
