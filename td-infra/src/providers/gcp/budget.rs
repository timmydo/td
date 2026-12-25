//! Local planning only. Quotes and usage assumptions belong to the operator.
use super::*;
use crate::providers::{positive, quantity};
use td_json::arena::Token;

pub(super) fn estimate(p: &Profile<'_>, file: &str, out: &mut impl Write) -> Result<()> {
    let mut bytes = [0; 4096];
    let mut tokens = [Token::EMPTY; 64];
    let data = crate::parse(crate::context::read(file, &mut bytes, false)?, &mut tokens)?;
    exact(data, 13)?;
    if field(data, "provider")? != "gcp"
        || field(data, "machine")? != p.machine()
        || field(data, "region")? != p.gcp().region
    {
        return Err("budget does not match provider, machine or region");
    }
    let positive = |name| positive(data, name);
    // A pair of u32 quantities times 31 days fits u128, including the sum.
    const HOURS: u128 = 31 * 24;
    let monthly =
        |name, units: u128| positive(name).map(|rate| (HOURS * rate * units).div_ceil(10_000));
    let limit = positive("limit_cents")?;
    let disk = u128::from(p.disk_gib());
    let compute = monthly("machine_micros_hour", 1u128)?;
    let ipv4 = monthly("ipv4_micros_hour", 1)?;
    let balanced = monthly("balanced_micros_gib_hour", disk)?;
    let image = monthly("image_micros_gib_hour", disk)?;
    let snapshot = monthly("snapshot_micros_gib_hour", quantity(data, "snapshot_gib")?)?;
    let egress = positive("egress_cents_gib")? * quantity(data, "egress_gib")?;
    let reserve = quantity(data, "reserve_cents")?;
    let total = compute + ipv4 + balanced + image + snapshot + egress + reserve;
    writeln!(out,concat!(
        r#"{{"type":"monthly-estimate","provider":"gcp","project":"{}","zone":"{}","name":"{}","#,
        r#""machine":"{}","disk_gib":{},"hours":{},"currency":"USD","compute_cents":{},"ipv4_cents":{},"#,
        r#""disk_cents":{},"image_cents":{},"snapshot_cents":{},"egress_cents":{},"reserve_cents":{},"#,
        r#""total_cents":{},"limit_cents":{},"within_limit":{}}}"#),
        p.project(),p.zone(),p.name(),p.machine(),disk,HOURS,compute,ipv4,balanced,image,snapshot,egress,reserve,total,limit,total<limit)
        .map_err(|_|"output failed")
}
