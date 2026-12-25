//! Local planning only. Rates and usage assumptions belong to the operator.
use super::{exact, field, Profile, Result, Write, OUTPUT};
use crate::providers::{positive, quantity};
use td_json::arena::Token;

pub(super) fn estimate(p: &Profile<'_>, file: &str, out: &mut impl Write) -> Result<()> {
    let mut bytes = [0; 4096];
    let mut tokens = [Token::EMPTY; 64];
    let data = crate::parse(crate::context::read(file, &mut bytes, false)?, &mut tokens)?;
    exact(data, 12)?;
    if field(data, "provider")? != "azure"
        || field(data, "machine")? != p.machine
        || field(data, "location")? != p.location
    {
        return Err("budget does not match provider, machine or location");
    }
    const HOURS: u128 = 31 * 24;
    let hourly = |key| positive(data, key).map(|rate| (HOURS * rate).div_ceil(10_000));
    let compute = hourly("machine_micros_hour")?;
    let ipv4 = hourly("ipv4_micros_hour")?;
    let system = positive(data, "system_disk_cents")?;
    let disk = positive(data, "data_disk_cents")?;
    let image = positive(data, "image_cents")?;
    let egress = positive(data, "egress_cents_gib")? * quantity(data, "egress_gib")?;
    let reserve = quantity(data, "reserve_cents")?;
    let limit = positive(data, "limit_cents")?;
    let total = compute + ipv4 + system + disk + image + egress + reserve;
    writeln!(
        out,
        concat!(
            r#"{{"type":"monthly-estimate","provider":"azure","location":"{}","name":"{}","machine":"{}","#,
            r#""disk_gib":{},"hours":{},"currency":"USD","compute_cents":{},"ipv4_cents":{},"system_disk_cents":{},"#,
            r#""data_disk_cents":{},"image_cents":{},"egress_cents":{},"reserve_cents":{},"#,
            r#""total_cents":{},"limit_cents":{},"within_limit":{}}}"#
        ),
        p.location,
        p.namespace,
        p.machine,
        p.disk_gib,
        HOURS,
        compute,
        ipv4,
        system,
        disk,
        image,
        egress,
        reserve,
        total,
        limit,
        total < limit
    )
    .map_err(|_| OUTPUT)
}
