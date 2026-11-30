#[cfg(feature = "ai")]
mod aiclear;
#[cfg(feature = "ai")]
mod aicontext;
#[cfg(feature = "ai")]
mod ask;
mod invite;
mod ping;

#[cfg(feature = "ai")]
pub use self::{aiclear::*, aicontext::*, ask::*};
pub use self::{invite::*, ping::*};

use twilight_model::{
    guild::Permissions,
    id::{
        marker::{ChannelMarker, UserMarker},
        Id,
    },
};

use crate::core::Context;

/// Check cached bot permissions when guild & member metadata are available.
/// Returns `true` when metadata is missing so uncached channels never fail closed.
pub(crate) fn bot_has_channel_perms(
    ctx: &Context,
    channel_id: Id<ChannelMarker>,
    bot_id: Id<UserMarker>,
    required: Permissions,
) -> bool {
    let Ok(Some(guild_id)) = ctx.cache.channel(channel_id, |c| c.guild_id) else {
        return true;
    };
    if ctx.cache.member(guild_id, bot_id, |_| ()).is_err()
        || ctx.cache.role(guild_id.cast(), |_| ()).is_err()
    {
        return true;
    }
    ctx.cache
        .get_channel_permissions(bot_id, channel_id, Some(guild_id))
        .contains(required)
}
