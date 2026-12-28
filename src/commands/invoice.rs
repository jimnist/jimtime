use super::Command;
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use std::io::IsTerminal;
use std::path::Path;

use crate::cloud;
use crate::config::Config;
use crate::datarepo::{self, Sync};
use crate::harvest::HarvestApi;
use crate::daterange::RangeArgs;
use crate::invoice::mail::Mailer;
use crate::invoice::render::{self, currency_symbol};
use crate::invoice::{self as inv, Source, Status};
use crate::paths;
use crate::timeutil;
use crate::view::{fmt_amount, fmt_hours};

/// Draft, finalize, send and void invoices built from approved billable time
///
/// The flow: `draft` renders a preview and prints a fingerprint; `finalize`
/// numbers the invoice after you approve it, locks its entries, saves the
/// PDF, emails it, and uploads it to any configured cloud folder.
#[derive(Args)]
pub struct Invoice {
    #[command(subcommand)]
    cmd: InvoiceCmd,
}

/// Which time an invoice bills.
#[derive(Args)]
struct Scope {
    /// Client key from the config
    #[arg(long)]
    client: String,
    /// Only this project (key) of the client
    #[arg(long)]
    project: Option<String>,
    #[command(flatten)]
    range: RangeArgs,
    /// Also Cc this address on this invoice's email, on top of the client's
    /// email_cc and [email] cc (repeatable; part of the fingerprint)
    #[arg(long)]
    cc: Vec<String>,
}

#[derive(Subcommand)]
enum InvoiceCmd {
    /// Render a preview PDF of what would be invoiced; changes nothing
    Draft {
        #[command(flatten)]
        scope: Scope,
        /// Do not open the PDF
        #[arg(long)]
        no_open: bool,
    },
    /// Number, save, lock, email and upload an invoice, after your approval
    ///
    /// Interactively, shows the PDF and asks. Otherwise requires
    /// `--confirm <fingerprint>` from `invoice draft`, and refuses if what
    /// would be billed has changed since.
    Finalize {
        #[command(flatten)]
        scope: Scope,
        /// The fingerprint printed by `invoice draft`
        #[arg(long)]
        confirm: Option<String>,
        /// Finalize without emailing (send later with `invoice send`)
        #[arg(long)]
        no_send: bool,
        /// Do not open the PDF for the interactive preview
        #[arg(long)]
        no_open: bool,
    },
    /// Email a finalized invoice (again)
    Send {
        number: String,
        /// Also send to this address (repeatable)
        #[arg(long)]
        to: Vec<String>,
        /// Also Cc this address (repeatable)
        #[arg(long)]
        cc: Vec<String>,
    },
    /// Void an invoice: its entries become invoiceable again; the number stays used
    Void { number: String },
    /// Record that an invoice was paid
    Paid {
        number: String,
        /// The day it was paid, YYYY-MM-DD (default: today)
        #[arg(long)]
        date: Option<String>,
        /// Take a recorded payment back
        #[arg(long, conflicts_with = "date")]
        undo: bool,
    },
    /// List invoices, with what is paid, open and overdue
    List {
        /// Only this client (key)
        #[arg(long)]
        client: Option<String>,
    },
    /// Open an invoice's PDF
    Open { number: String },
    /// Import invoicing history from Harvest (read-only there; re-runnable)
    ///
    /// Saves each Harvest invoice as a record with its PDF, locks the entries
    /// Harvest billed so they are never invoiced again, and adds Harvest-only
    /// time to the store. Run with --dry-run first.
    ImportHarvest {
        /// Show what would change without writing anything
        #[arg(long)]
        dry_run: bool,
    },
}

impl Command for Invoice {
    async fn run(&self) -> Result<()> {
        match &self.cmd {
            InvoiceCmd::Draft { scope, no_open } => draft(scope, *no_open).await,
            InvoiceCmd::Finalize {
                scope,
                confirm,
                no_send,
                no_open,
            } => finalize(scope, confirm.as_deref(), *no_send, *no_open).await,
            InvoiceCmd::Send { number, to, cc } => send(number, to, cc).await,
            InvoiceCmd::Void { number } => void(number),
            InvoiceCmd::Paid { number, date, undo } => paid(number, date.as_deref(), *undo),
            InvoiceCmd::List { client } => list(client.as_deref()),
            InvoiceCmd::Open { number } => {
                let i = inv::Invoice::load(number)?;
                render::open(&i.pdf_path()?)
            }
            InvoiceCmd::ImportHarvest { dry_run } => import_harvest(*dry_run).await,
        }
    }
}

/// Select and price the time in scope, reporting what was held back.
fn build(config: &Config, scope: &Scope) -> Result<inv::Invoice> {
    if !scope.range.is_set() {
        bail!(
            "choose the period to bill, e.g. --last-month, --month, or --from YYYY-MM-DD --to YYYY-MM-DD"
        );
    }
    let (from, to) = scope.range.resolve()?;
    let sel = inv::select(
        config,
        &scope.client,
        scope.project.as_deref(),
        &timeutil::dates_between(from, to),
    )?;
    if sel.held_unapproved > 0 {
        eprintln!(
            "note: {} billable entr{} in this period {} unapproved{} and not included \
             (see `jimtime review --pending --client {} --from {} --to {}`).",
            sel.held_unapproved,
            if sel.held_unapproved == 1 { "y" } else { "ies" },
            if sel.held_unapproved == 1 { "is" } else { "are" },
            if sel.held_needs_review > 0 {
                format!(", {} flagged needs-review", sel.held_needs_review)
            } else {
                String::new()
            },
            scope.client,
            inv::fmt_date(from),
            inv::fmt_date(to),
        );
    }
    if sel.lines.is_empty() {
        bail!(
            "nothing to invoice for {} from {} to {}: no approved, billable, un-invoiced time",
            scope.client,
            inv::fmt_date(from),
            inv::fmt_date(to)
        );
    }
    if sel.harvest_linked > 0 {
        eprintln!(
            "WARNING: {} of these entr{} {} also pushed to Harvest. If you invoice this client from \
             Harvest too, this double-bills them.",
            sel.harvest_linked,
            if sel.harvest_linked == 1 { "y" } else { "ies" },
            if sel.harvest_linked == 1 { "was" } else { "were" },
        );
    }
    let mut i = inv::Invoice::build(
        config,
        &scope.client,
        sel.lines,
        timeutil::today_naive()?,
        (from, to),
    )?;
    // A one-off Cc joins the snapshot, so it is in the fingerprint and on the
    // record like the configured ones.
    i.client.email_cc.extend(scope.cc.iter().cloned());
    Ok(i)
}

/// Quote a value for the shell when it needs it (`Name <a@b.c>` does).
fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "@._+-".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Why jimtime will not email an invoice, if it will not: `--no-send`, or no
/// `[email]` section (you send invoices yourself). `None` means it emails.
fn not_emailing(config: &Config, no_send: bool) -> Option<&'static str> {
    if no_send {
        Some("--no-send")
    } else if config.email.is_none() {
        Some("no [email] configured")
    } else {
        None
    }
}

/// Print the invoice summary; `not_emailing` says why recipients are moot.
fn summary(config: &Config, i: &inv::Invoice, not_emailing: Option<&str>) {
    outln!("Invoice {} for {} ({})", i.number, i.client.name, i.client_key);
    outln!("  Period:      {} to {}", i.period_from, i.period_to);
    outln!("  Issued/due:  {} / {}", i.issue_date, i.due_date);
    outln!(
        "  Lines:       {} entr{}, {}h",
        i.lines.len(),
        if i.lines.len() == 1 { "y" } else { "ies" },
        fmt_hours(i.total_hours)
    );
    outln!(
        "  Total:       {}{} {}",
        currency_symbol(&i.currency),
        fmt_amount(i.total),
        i.currency
    );
    match not_emailing {
        None => {
            let r = i.recipients(config);
            outln!("  Email to:    {}", list_or_none(&r.to));
            if !r.cc.is_empty() {
                outln!("  Cc:          {}", r.cc.join(", "));
            }
            if !r.bcc.is_empty() {
                outln!("  Bcc:         {}", r.bcc.join(", "));
            }
        }
        Some(why) => outln!("  Email:       you send it ({why})"),
    }
}

fn list_or_none(v: &[String]) -> String {
    if v.is_empty() {
        "(none)".into()
    } else {
        v.join(", ")
    }
}

/// The next invoice number, continuing past Harvest's numbers when
/// `numbering` is on in harvest.toml. If Harvest cannot be read then, this
/// fails rather than risk issuing a number Harvest already used.
async fn next_number(config: &Config, year: i32) -> Result<(String, u32)> {
    let external = if config.harvest.numbering {
        HarvestApi::from_env()
            .context("harvest.toml has numbering = true, so Harvest credentials are needed")?
            .invoice_numbers()
            .await
            .context(
                "reading Harvest's invoice numbers (numbering = true in harvest.toml); \
                 refusing to guess the next number",
            )?
    } else {
        Vec::new()
    };
    inv::next_number(config, year, &inv::all()?, &external)
}

async fn draft(scope: &Scope, no_open: bool) -> Result<()> {
    let config = Config::load()?;
    let i = build(&config, scope)?;
    let client = config.client(&scope.client)?;
    let template = config.template_for(client)?;
    let out = paths::drafts_dir()?.join(format!("{}-draft.pdf", scope.client));
    render::pdf(&config, &i, template.as_deref(), true, &out).await?;

    summary(&config, &i, not_emailing(&config, false));
    let fp = i.fingerprint(&config);
    outln!("  Fingerprint: {fp}");
    // Informational: finalize pulls first and computes it again.
    match next_number(&config, i.year).await {
        Ok((n, _)) => outln!("  Next number: {n}"),
        Err(e) => eprintln!("warning: could not work out the next invoice number: {e:#}"),
    }
    outln!("\nPreview: {}", out.display());
    if !no_open {
        render::open(&out)?;
    }
    outln!(
        "\nNothing was saved. To finalize exactly this invoice:\n  jimtime invoice finalize --client {}{} --from {} --to {}{} --confirm {fp}",
        scope.client,
        scope
            .project
            .as_ref()
            .map(|p| format!(" --project {p}"))
            .unwrap_or_default(),
        i.period_from,
        i.period_to,
        scope
            .cc
            .iter()
            .map(|a| format!(" --cc {}", shell_quote(a)))
            .collect::<String>(),
    );
    Ok(())
}

async fn finalize(scope: &Scope, confirm: Option<&str>, no_send: bool, no_open: bool) -> Result<()> {
    let config = Config::load()?;
    // Everything that could stop the send is checked before anything is written.
    // With no [email] section the invoice is yours to send, like --no-send; an
    // [email] section that cannot work (no password) is still an error, since
    // it says you meant jimtime to send it.
    let skip_email = not_emailing(&config, no_send);
    let mailer = match skip_email {
        Some(_) => None,
        None => Some(Mailer::from_config(&config)?),
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if confirm.is_none() && !interactive {
        bail!(
            "finalize needs your approval: run `jimtime invoice draft` first, look at the PDF, \
             then pass --confirm <fingerprint>"
        );
    }

    // Numbers must never collide, so this must see the latest invoices.
    let sync = Sync::begin("invoice finalize", true)?;
    let mut i = build(&config, scope)?;
    let (number, seq) = next_number(&config, i.year).await?;
    i.number = number.clone();
    i.seq = seq;
    i.status = Status::Finalized;
    if let Some(m) = &mailer {
        m.check_recipients(&config, &i)?;
    }
    let fp = i.fingerprint(&config);

    let client = config.client(&scope.client)?;
    let template = config.template_for(client)?;
    let staged = paths::drafts_dir()?.join(format!("{number}.pdf"));
    render::pdf(&config, &i, template.as_deref(), false, &staged).await?;

    match confirm {
        Some(c) if c != fp => bail!(
            "what would be billed has changed since the draft (fingerprint {c}, now {fp}).\n\
             Run `jimtime invoice draft` again and check it."
        ),
        Some(_) => summary(&config, &i, skip_email),
        None => {
            summary(&config, &i, skip_email);
            outln!("\nPreview: {}", staged.display());
            if !no_open {
                render::open(&staged)?;
            }
            let action = if mailer.is_some() {
                format!("Finalize invoice {number} and email it")
            } else {
                format!("Finalize invoice {number} (you send it)")
            };
            if !ask(&format!("\n{action}? [y/N] "))? {
                let _ = std::fs::remove_file(&staged);
                outln!("Not finalized. Nothing was saved.");
                return Ok(());
            }
        }
    }

    // The point of no return: lock the entries, then record the invoice.
    // The stored PDF takes the client-facing name, recorded so a later
    // `invoice.file_name` change can't orphan it.
    i.pdf_file = Some(i.pdf_name(&config)?);
    inv::set_entry_invoice(&i.lines, &number, true)?;
    i.save()?;
    let pdf = i.pdf_path()?;
    move_file(&staged, &pdf)?;
    datarepo::note_write(&pdf);
    sync.checkpoint(&format!(
        "invoice: finalize {number} for {} ({}{})",
        i.client_key,
        currency_symbol(&i.currency),
        fmt_amount(i.total)
    ))?;
    outln!("\nFinalized invoice {number}: {}", pdf.display());

    if let Some(m) = &mailer {
        match m.send(&config, &i, &pdf).await {
            Ok(ev) => {
                outln!("Emailed to {}", ev.to.join(", "));
                if !ev.cc.is_empty() {
                    outln!("  Cc: {}", ev.cc.join(", "));
                }
                i.sent.push(ev);
                i.save()?;
            }
            Err(e) => {
                sync.commit(&format!("invoice: {number} finalized, not sent"))?;
                return Err(e.context(format!(
                    "invoice {number} is finalized but was NOT emailed; retry with `jimtime invoice send {number}`"
                )));
            }
        }
    } else {
        outln!(
            "Not emailed ({}). Send it yourself, attached as {:?}.\n\
             When it's paid: jimtime invoice paid {number}",
            skip_email.unwrap_or("not emailing"),
            i.pdf_name(&config)?
        );
    }

    upload(&config, &mut i, &pdf).await?;
    sync.commit(&format!("invoice: {number} issued"))
}

/// Upload to configured cloud folders, recording successes and warning about
/// failures without failing the command.
async fn upload(config: &Config, i: &mut inv::Invoice, pdf: &Path) -> Result<()> {
    let before = i.uploads.len();
    for (p, e) in cloud::upload_all(config, i, pdf).await {
        eprintln!(
            "warning: could not upload to {}: {e:#}\n  Retry with `jimtime cloud upload {}`",
            p.name(),
            i.number
        );
    }
    if i.uploads.len() != before {
        i.save()?;
    }
    Ok(())
}

async fn send(number: &str, extra_to: &[String], extra_cc: &[String]) -> Result<()> {
    let config = Config::load()?;
    let mailer = Mailer::from_config(&config)?;
    let sync = Sync::begin("invoice send", false)?;
    let mut i = inv::Invoice::load(number)?;
    if i.status == Status::Void {
        bail!("invoice {number} is void");
    }
    // One-off recipients go on this email only; the send event records them.
    let mut outgoing = i.clone();
    outgoing.client.email_to.extend(extra_to.iter().cloned());
    outgoing.client.email_cc.extend(extra_cc.iter().cloned());
    mailer.check_recipients(&config, &outgoing)?;
    let pdf = i.pdf_path()?;
    let ev = mailer.send(&config, &outgoing, &pdf).await?;
    outln!("Emailed invoice {number} to {}", ev.to.join(", "));
    if !ev.cc.is_empty() {
        outln!("  Cc: {}", ev.cc.join(", "));
    }
    i.sent.push(ev);
    i.save()?;
    sync.commit(&format!("invoice: {number} sent"))
}

fn void(number: &str) -> Result<()> {
    let sync = Sync::begin("invoice void", false)?;
    let mut i = inv::Invoice::load(number)?;
    if i.status == Status::Void {
        bail!("invoice {number} is already void");
    }
    if i.source == Source::Harvest {
        bail!(
            "invoice {number} was issued in Harvest; void it there, then re-run \
             `jimtime invoice import-harvest`"
        );
    }
    if let Some(d) = &i.paid_date {
        bail!("invoice {number} was paid on {d}; `jimtime invoice paid {number} --undo` first");
    }
    inv::set_entry_invoice(&i.lines, number, false)?;
    i.status = Status::Void;
    i.voided_at = Some(timeutil::now_rfc3339()?);
    i.save()?;
    sync.commit(&format!("invoice: void {number}"))?;

    outln!(
        "Voided invoice {number}. Its {} entr{} can be invoiced again; the number stays used.",
        i.lines.len(),
        if i.lines.len() == 1 { "y" } else { "ies" }
    );
    if let Some(last) = i.sent.last() {
        outln!(
            "It was emailed to {} on {} - let them know it is void.",
            last.to.join(", "),
            last.at
        );
    }
    Ok(())
}

fn list(client: Option<&str>) -> Result<()> {
    let all: Vec<inv::Invoice> = inv::all()?
        .into_iter()
        .filter(|i| client.is_none_or(|c| i.client_key == c))
        .collect();
    if all.is_empty() {
        outln!("No invoices.");
        return Ok(());
    }
    outln!(
        "{:<12} {:<10}  {:<24} {:>14}  STATUS",
        "NUMBER", "ISSUED", "CLIENT", "TOTAL"
    );
    let today = timeutil::today_naive()?;
    // Listing works without a valid config; it only decides "not sent" vs "open".
    let tracks_sends = Config::load_optional()
        .ok()
        .flatten()
        .is_some_and(|c| c.email.is_some());
    let mut outstanding: std::collections::BTreeMap<&str, f64> = Default::default();
    for i in &all {
        let mut notes = Vec::new();
        if i.source == Source::Harvest {
            notes.push("from Harvest");
        }
        if !i.uploads.is_empty() {
            notes.push("uploaded");
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join(", "))
        };
        outln!(
            "{:<12} {:<10}  {:<24} {:>14}  {}{notes}",
            i.number,
            i.issue_date,
            truncate(&i.client.name, 24),
            format!("{} {}", fmt_amount(i.total), i.currency),
            i.payment_status(today, tracks_sends),
        );
        if i.is_outstanding() {
            *outstanding.entry(&i.currency).or_default() += i.total;
        }
    }
    for (currency, total) in outstanding {
        outln!("\nOutstanding: {} {currency}", fmt_amount(total));
    }
    Ok(())
}

fn paid(number: &str, date: Option<&str>, undo: bool) -> Result<()> {
    let sync = Sync::begin("invoice paid", false)?;
    let mut i = inv::Invoice::load(number)?;
    if i.status == Status::Void {
        bail!("invoice {number} is void");
    }
    if undo {
        if i.paid_date.take().is_none() {
            bail!("invoice {number} is not marked paid");
        }
        i.save()?;
        sync.commit(&format!("invoice: {number} not paid"))?;
        outln!("Invoice {number} is no longer marked paid.");
        return Ok(());
    }
    let date = match date {
        Some(d) => timeutil::parse_date(d)?,
        None => timeutil::today()?,
    };
    if date < i.issue_date {
        bail!("{date} is before invoice {number} was issued ({})", i.issue_date);
    }
    if let Some(prev) = &i.paid_date {
        eprintln!("note: invoice {number} was marked paid on {prev}; now {date}");
    }
    i.paid_date = Some(date.clone());
    i.save()?;
    sync.commit(&format!("invoice: {number} paid {date}"))?;
    outln!(
        "Invoice {number} ({} {}) paid on {date}.",
        fmt_amount(i.total),
        i.currency
    );
    Ok(())
}

async fn import_harvest(dry_run: bool) -> Result<()> {
    let config = Config::load()?;
    let api = HarvestApi::from_env()
        .context("importing from Harvest needs its credentials (read-only)")?;
    // Invoice numbers and entries must land on the latest data.
    let sync = Sync::begin("invoice import-harvest", !dry_run)?;
    let r = crate::invoice::harvest_import::run(&config, &api, dry_run).await?;

    let verb = if dry_run { "Would" } else { "Did" };
    outln!("{verb} import from Harvest:");
    let list = |v: &[String]| if v.is_empty() { "none".to_string() } else { v.join(", ") };
    outln!("  New invoice records:        {}", list(&r.records_new));
    outln!("  Changed in Harvest:         {}", list(&r.records_refreshed));
    outln!("  Unchanged:                  {}", list(&r.records_unchanged));
    outln!("  Entries locked to invoices: {}", r.locked);
    outln!("  Entries added, invoiced:    {}", r.backfilled_invoiced);
    outln!(
        "  Entries added, unbilled:    {}{}",
        r.backfilled_unbilled,
        if r.backfilled_unbilled > 0 {
            " (flagged needs-review)"
        } else {
            ""
        }
    );
    if !r.drafts_skipped.is_empty() {
        outln!(
            "  Draft invoices skipped:     {} (not issued; import again once they are)",
            list(&r.drafts_skipped)
        );
    }
    if dry_run {
        outln!("\nNothing was written. Run without --dry-run to import.");
        return Ok(());
    }
    sync.commit(&format!(
        "invoice: import Harvest history ({} invoices, {} entries added, {} locked)",
        r.records_new.len() + r.records_refreshed.len(),
        r.backfilled_invoiced + r.backfilled_unbilled,
        r.locked
    ))
}

fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(width - 1).collect();
        out.push('…');
        out
    }
}

fn ask(question: &str) -> Result<bool> {
    out!("{question}");
    crate::out::flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn move_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(from, to)
        .or_else(|_| std::fs::copy(from, to).map(|_| ()).and_then(|_| std::fs::remove_file(from)))
        .with_context(|| format!("moving the PDF to {}", to.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        [tasks.dev]
        name = "Dev"
        [clients.acme]
        name = "Acme"
        [clients.acme.projects.web]
        name = "Web"
        default_task = "dev"
    "#;

    #[test]
    fn without_an_email_section_you_send_invoices_yourself() {
        let c = Config::parse(BASE).unwrap();
        assert_eq!(not_emailing(&c, false), Some("no [email] configured"));
        assert_eq!(not_emailing(&c, true), Some("--no-send"));
    }

    #[test]
    fn with_an_email_section_jimtime_sends_unless_told_not_to() {
        let text = format!(
            "{BASE}\n[email]\nhost = \"smtp.example.com\"\nusername = \"me\"\nfrom = \"me@example.com\"\n"
        );
        let c = Config::parse(&text).unwrap();
        assert_eq!(not_emailing(&c, false), None);
        assert_eq!(not_emailing(&c, true), Some("--no-send"));
    }
}
