use super::*;
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveTime};

#[derive(Clone, Copy, Debug)]
pub struct Morning {
    pub enabled: bool,
    pub lead_minutes: u16,
    /// Offset at now_ms, refreshed by the team's timezone resolver on each tick.
    pub offset_minutes: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub day: NaiveDate,
    pub start: NaiveTime,
    pub standup: NaiveTime,
    pub active: bool,
}

impl Morning {
    pub fn window(self, now_ms: i64) -> Result<Option<Window>> {
        if !self.enabled {
            return Ok(None);
        }
        if !(1..=600).contains(&self.lead_minutes) || !(-840..=840).contains(&self.offset_minutes) {
            return Err(invalid("invalid standup settings"));
        }
        let offset = FixedOffset::east_opt(self.offset_minutes * 60)
            .ok_or_else(|| invalid("invalid standup offset"))?;
        let local = DateTime::from_timestamp_millis(now_ms)
            .and_then(|now| now.naive_utc().checked_add_offset(offset))
            .ok_or_else(|| invalid("invalid standup clock"))?;
        // Compare local wall time. Never apply the offset at a future
        // standup to determine today's date before a DST transition.
        let day = local.date();
        let standup = day
            .and_hms_opt(10, 0, 0)
            .ok_or_else(|| invalid("invalid local standup"))?;
        let start = standup
            .checked_sub_signed(Duration::minutes(self.lead_minutes.into()))
            .ok_or_else(|| invalid("invalid local window"))?;
        Ok(Some(Window {
            day,
            start: start.time(),
            standup: standup.time(),
            active: local >= start && local < standup,
        }))
    }
}
