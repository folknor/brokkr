//! Exact encoded publication sizes. Charge an iteration before retaining it
//! and reserve enough space to publish the prefix as a failed run.

use std::io::{self, Write};

use crate::error::DevError;
use brokkr_bench_store::{Iteration, RunDocument, RunOutcome, wire};

const LIMIT: u64 = wire::MAX_REQUEST_BYTES;
pub(super) const REASON: &str = "the next evidence would exceed the document byte limit";

struct Count(u64);

impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn size(value: &impl serde::Serialize) -> Result<u64, DevError> {
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)
        .map_err(|error| DevError::Database(format!("cannot encode bench publication: {error}")))?;
    Ok(count.0)
}

pub(super) fn too_large(uuid: &str) -> DevError {
    DevError::Database(format!(
        "run {uuid} exceeds the {} encoded publication limit",
        crate::output::format_bytes(LIMIT)
    ))
}

pub(super) fn encode(document: &RunDocument) -> Result<Vec<u8>, DevError> {
    let request = wire::publication(document);
    let size = size(&request)?;
    if size > LIMIT {
        return Err(too_large(&document.uuid));
    }
    let capacity = usize::try_from(size).map_err(|_| too_large(&document.uuid))?;
    let mut body = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut body, &request).map_err(|error| {
        DevError::Database(format!("cannot encode run {}: {error}", document.uuid))
    })?;
    Ok(body)
}

pub(super) struct Budget {
    /// Exact size with a reserved failure outcome and all accepted iterations.
    used: u64,
    outcome: u64,
    config: u64,
}

impl Budget {
    pub(super) fn start(document: &RunDocument) -> Result<Self, DevError> {
        let outcome = size(&Self::overflow())?;
        let used = size(&wire::publication(document))? - size(&document.outcome)? + outcome;
        if used > LIMIT {
            return Err(too_large(&document.uuid));
        }
        Ok(Self {
            used,
            outcome,
            config: size(&document.config)?,
        })
    }

    pub(super) fn overflow() -> RunOutcome {
        RunOutcome::Failed {
            reason: REASON.into(),
        }
    }

    pub(super) fn remaining(&self) -> usize {
        usize::try_from(LIMIT - self.used).unwrap_or(usize::MAX)
    }

    pub(super) fn admit(
        &mut self,
        document: &RunDocument,
        iteration: &Iteration,
        config: Option<&str>,
    ) -> Result<bool, DevError> {
        let config = config
            .map(|text| size(&text))
            .transpose()?
            .unwrap_or(self.config);
        let separator = u64::from(!document.iterations.is_empty());
        let used = self.used - self.config + config + size(iteration)? + separator;
        if used > LIMIT {
            return Ok(false);
        }
        self.used = used;
        self.config = config;
        Ok(true)
    }

    pub(super) fn finish(&self, outcome: RunOutcome) -> Result<RunOutcome, DevError> {
        if self.used - self.outcome + size(&outcome)? <= LIMIT {
            Ok(outcome)
        } else {
            Ok(Self::overflow())
        }
    }
}

#[cfg(test)]
#[test]
fn budget_charges_the_exact_envelope_with_escaped_config_and_multiple_iterations()
-> Result<(), DevError> {
    let mut document = super::results::tests::run(101, "cat", 'a', 20, 10);
    let iterations = std::mem::take(&mut document.iterations);
    document.schedule = None;
    let mut budget = Budget::start(&document)?;
    let next_config = concat!(r#"x = "quoted string""#, "\n");
    for (index, iteration) in iterations.into_iter().cycle().take(2).enumerate() {
        let config = (index == 0).then_some(next_config);
        assert!(budget.admit(&document, &iteration, config)?);
        if let Some(config) = config {
            document.config = config.to_owned();
        }
        document.iterations.push(iteration);
    }
    document.outcome = Budget::overflow();
    assert_eq!(budget.used, encode(&document)?.len() as u64);
    Ok(())
}
