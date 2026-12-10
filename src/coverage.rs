//! Uploads customer-produced coverage at an explicit tested commit.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::{Args, Subcommand, ValueEnum};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use crate::Verdict;
use crate::api::Api;
use crate::model::{CoverageUploadRequest, CoverageUploadResponse, UploadedReport};
use crate::text::one_line;

const MAX_BODY_BYTES: usize = 30 << 20;

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Upload LCOV, Cobertura, `JaCoCo` or Go reports. Requires coverage:write
    /// on a token restricted to this repository, with live GitHub write access.
    Upload(UploadArgs),
}

#[derive(Debug, Args)]
pub(crate) struct UploadArgs {
    /// Full lowercase 40-character SHA that the reports tested; never a branch.
    #[arg(long, value_name = "SHA")]
    commit: String,
    /// Proofline repository ID receiving the reports.
    #[arg(long, value_name = "UUID")]
    repository_id: Uuid,
    /// Report file. Relative paths name reports; absolute paths use the file name.
    /// Repeat for up to 50 reports with distinct names.
    #[arg(long = "report", value_name = "FILE", required = true)]
    reports: Vec<PathBuf>,
    /// Exit 3 unless Proofline read every report as one of these formats.
    /// Repeat to allow several. The reports are recorded either way.
    #[arg(long = "expect-format", value_name = "FORMAT")]
    expected_formats: Vec<Format>,
    /// Print the recorded upload as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
#[value(rename_all = "SCREAMING_SNAKE_CASE")]
enum Format {
    Lcov,
    Cobertura,
    Jacoco,
    GoProfile,
}

pub(crate) async fn request(args: &UploadArgs) -> anyhow::Result<CoverageUploadRequest> {
    if args.commit.len() != 40
        || !args
            .commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        bail!("--commit must name the full lowercase 40-character SHA the reports tested");
    }
    if args.reports.is_empty() || args.reports.len() > 50 {
        bail!("name between 1 and 50 coverage report files");
    }
    let mut names = BTreeSet::new();
    let mut reports = Vec::with_capacity(args.reports.len());
    let mut remaining = MAX_BODY_BYTES;
    for path in &args.reports {
        let name = report_name(path)?;
        if !names.insert(name.clone()) {
            bail!("coverage report names must be distinct: {name:?}");
        }
        let file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("could not open coverage report {}", path.display()))?;
        let mut bytes = Vec::new();
        file.take(u64::try_from(remaining)? + 1)
            .read_to_end(&mut bytes)
            .await
            .with_context(|| format!("could not read coverage report {}", path.display()))?;
        if bytes.len() > remaining {
            bail!("the coverage upload body is larger than 30 MiB");
        }
        remaining -= bytes.len();
        reports.push(UploadedReport {
            name,
            content: String::from_utf8(bytes)
                .with_context(|| format!("coverage report {} is not UTF-8", path.display()))?,
        });
    }
    let request = CoverageUploadRequest {
        tested_sha: args.commit.clone(),
        reports,
    };
    if serde_json::to_vec(&request)?.len() > MAX_BODY_BYTES {
        bail!("the coverage upload body is larger than 30 MiB after JSON encoding");
    }
    Ok(request)
}

fn report_name(path: &Path) -> anyhow::Result<String> {
    let path = if path.is_absolute() {
        Path::new(
            path.file_name()
                .context("a coverage report needs a file name")?,
        )
    } else {
        path
    };
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .filter(|value| !value.contains(['\\', ':']))
                    .context("coverage report names must be UTF-8 without a backslash or colon")?;
                parts.push(part);
            }
            _ => bail!("relative coverage report paths cannot contain parent directories"),
        }
    }
    if parts.is_empty() {
        bail!("a coverage report needs a file name");
    }
    Ok(parts.join("/"))
}

pub(crate) async fn upload(
    api: &Api,
    args: &UploadArgs,
    request: &CoverageUploadRequest,
) -> anyhow::Result<Verdict> {
    let result = api
        .upload_coverage_reports(args.repository_id, request)
        .await?;
    let mut stdout = std::io::stdout().lock();
    if args.json {
        writeln!(stdout, "{}", serde_json::to_string(&result)?)?;
    } else {
        writeln!(
            stdout,
            "Coverage report {}: {} of {} instrumented lines covered; tested commit {}.",
            result.report_id,
            result.covered_lines,
            result.instrumented_lines,
            crate::text::terminal_safe(&result.tested_sha),
        )?;
        for (report, format) in read_formats(request, &result) {
            writeln!(
                stdout,
                "  {} read as {}",
                one_line(&report.name),
                read_as(format),
            )?;
        }
        if !result.created {
            writeln!(stdout, "These reports were already recorded.")?;
        }
    }
    Ok(check_formats(request, &result, &args.expected_formats))
}

fn read_formats<'a>(
    request: &'a CoverageUploadRequest,
    result: &'a CoverageUploadResponse,
) -> impl Iterator<Item = (&'a UploadedReport, Option<&'a str>)> {
    request
        .reports
        .iter()
        .enumerate()
        .map(|(index, report)| (report, result.formats.get(index).map(String::as_str)))
}

fn read_as(format: Option<&str>) -> String {
    format.map_or_else(|| "an unreported format".to_owned(), one_line)
}

fn check_formats(
    request: &CoverageUploadRequest,
    result: &CoverageUploadResponse,
    expected: &[Format],
) -> Verdict {
    if expected.is_empty() {
        return Verdict::Done;
    }
    let expected = expected.iter().copied().collect::<BTreeSet<_>>();
    let names = expected
        .iter()
        .filter_map(ValueEnum::to_possible_value)
        .map(|value| value.get_name().to_owned())
        .collect::<Vec<_>>();
    let wanted = match names.as_slice() {
        [rest @ .., last] if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    };
    let mut mismatched = false;
    for (report, format) in read_formats(request, result) {
        if format
            .and_then(|format| Format::from_str(format, false).ok())
            .is_some_and(|format| expected.contains(&format))
        {
            continue;
        }
        mismatched = true;
        crate::progress::say(&format!(
            "{} was read as {}, not {wanted}.",
            one_line(&report.name),
            read_as(format),
        ));
    }
    if !mismatched {
        return Verdict::Done;
    }
    crate::progress::say(&format!(
        "These reports are already recorded as coverage report {}; --expect-format only checks how they were read.",
        result.report_id
    ));
    Verdict::UnexpectedFormat
}
