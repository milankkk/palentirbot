use twilight_model::{
    channel::{
        ChannelType,
        permission_overwrite::{PermissionOverwrite, PermissionOverwriteType},
    },
    guild::Permissions,
    id::{
        Id,
        marker::{ChannelMarker, GuildMarker, RoleMarker, UserMarker},
    },
};

use crate::core::BotConfig;

use super::Cache;

impl Cache {
    fn get_guild_permissions(
        &self,
        user: Id<UserMarker>,
        guild: Id<GuildMarker>,
    ) -> (Permissions, Option<Vec<Id<RoleMarker>>>) {
        if BotConfig::try_get().is_some_and(|cfg| cfg.owners.contains(&user)) {
            return (Permissions::all(), None);
        }

        match self.is_guild_owner(guild, user) {
            Ok(false) => {}
            Ok(true) => return (Permissions::all(), None),
            Err(_) => return (Permissions::empty(), None),
        }

        let member_roles = match self.member(guild, user, |m| m.roles().to_owned()) {
            Ok(roles) => roles,
            Err(_) => return (Permissions::empty(), None),
        };

        // Discord excludes the @everyone role (id == guild_id) from member.roles,
        // so seed base permissions from it before merging explicit roles.
        let mut permissions = self
            .role(guild.cast(), |r| r.permissions)
            .unwrap_or_else(|_| Permissions::empty());

        if permissions.contains(Permissions::ADMINISTRATOR) {
            return (Permissions::all(), Some(member_roles));
        }

        for &role in &member_roles {
            if let Ok(role_permissions) = self.role(role, |r| r.permissions) {
                if role_permissions.contains(Permissions::ADMINISTRATOR) {
                    return (Permissions::all(), Some(member_roles));
                }

                permissions |= role_permissions;
            }
        }

        (permissions, Some(member_roles))
    }

    pub fn is_thread_channel(&self, channel: Id<ChannelMarker>) -> bool {
        self.channel(channel, |c| is_thread_kind(c.kind))
            .unwrap_or(false)
    }

    #[cfg_attr(not(feature = "ai"), allow(dead_code))]
    pub fn thread_parent_id(&self, channel: Id<ChannelMarker>) -> Option<Id<ChannelMarker>> {
        self.channel(channel, |c| {
            is_thread_kind(c.kind).then_some(c.parent_id).flatten()
        })
        .ok()
        .flatten()
    }

    pub fn required_send_permissions(&self, channel: Id<ChannelMarker>) -> Permissions {
        if self.is_thread_channel(channel) {
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES_IN_THREADS
        } else {
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES
        }
    }

    pub fn get_channel_permissions(
        &self,
        user: Id<UserMarker>,
        channel: Id<ChannelMarker>,
        guild: Option<Id<GuildMarker>>,
    ) -> Permissions {
        let guild = match guild {
            Some(guild) => guild,
            None => return Permissions::all(),
        };

        let (mut permissions, roles) = self.get_guild_permissions(user, guild);

        if permissions.contains(Permissions::ADMINISTRATOR) {
            return Permissions::all();
        }

        let mut is_thread = false;

        match self.channel(channel, |c| {
            is_thread = is_thread_kind(c.kind);
            if is_thread {
                c.parent_id
            } else if let (Some(overwrites), Some(roles)) =
                (c.permission_overwrites.as_deref(), roles.as_deref())
            {
                Self::text_channel_permissions(&mut permissions, user, guild, overwrites, roles);
                None
            } else if c.permission_overwrites.is_none() {
                c.parent_id
            } else {
                None
            }
        }) {
            Ok(Some(parent_id)) => {
                if let Some(roles) = roles.as_deref() {
                    let parent_found = self
                        .channel(parent_id, |c| {
                            if let Some(overwrites) = c.permission_overwrites.as_deref() {
                                Self::text_channel_permissions(
                                    &mut permissions,
                                    user,
                                    guild,
                                    overwrites,
                                    roles,
                                );
                            }
                        })
                        .is_ok();
                    if is_thread && !parent_found {
                        return Permissions::empty();
                    }
                }
            }
            Ok(None) if is_thread => return Permissions::empty(),
            Ok(None) => {}
            Err(_) => return Permissions::empty(),
        }

        if !permissions.contains(Permissions::VIEW_CHANNEL) {
            return Permissions::empty();
        }
        let send_perm = if is_thread {
            Permissions::SEND_MESSAGES_IN_THREADS
        } else {
            Permissions::SEND_MESSAGES
        };
        if !permissions.contains(send_perm) {
            permissions.remove(
                Permissions::EMBED_LINKS
                    | Permissions::ATTACH_FILES
                    | Permissions::MENTION_EVERYONE
                    | Permissions::SEND_TTS_MESSAGES,
            );
        }

        permissions
    }

    fn text_channel_permissions(
        permissions: &mut Permissions,
        user: Id<UserMarker>,
        guild: Id<GuildMarker>,
        permission_overwrites: &[PermissionOverwrite],
        roles: &[Id<RoleMarker>],
    ) {
        let mut everyone_allowed = Permissions::empty();
        let mut everyone_denied = Permissions::empty();
        let mut user_allowed = Permissions::empty();
        let mut user_denied = Permissions::empty();
        let mut role_allowed = Permissions::empty();
        let mut role_denied = Permissions::empty();

        for overwrite in permission_overwrites {
            match overwrite.kind {
                PermissionOverwriteType::Member => {
                    if overwrite.id.cast() == user {
                        user_allowed |= overwrite.allow;
                        user_denied |= overwrite.deny;
                    }
                }
                PermissionOverwriteType::Role => {
                    if overwrite.id.cast() == guild {
                        everyone_allowed |= overwrite.allow;
                        everyone_denied |= overwrite.deny
                    } else if roles.contains(&overwrite.id.cast()) {
                        role_allowed |= overwrite.allow;
                        role_denied |= overwrite.deny;
                    }
                }
                _ => {}
            }
        }

        *permissions &= !everyone_denied;
        *permissions |= everyone_allowed;

        *permissions &= !role_denied;
        *permissions |= role_allowed;

        *permissions &= !user_denied;
        *permissions |= user_allowed;
    }
}

fn is_thread_kind(kind: ChannelType) -> bool {
    matches!(
        kind,
        ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::AnnouncementThread
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_model::{
        channel::Channel,
        gateway::{
            event::Event,
            payload::incoming::{ChannelCreate, GuildCreate, MemberAdd},
        },
        guild::{
            AfkTimeout, DefaultMessageNotificationLevel, ExplicitContentFilter, Guild, Member,
            MemberFlags, MfaLevel, NSFWLevel, Permissions, PremiumTier, Role, RoleFlags,
            SystemChannelFlags, VerificationLevel,
        },
        user::User,
        util::Timestamp,
    };

    #[allow(deprecated)]
    fn make_role(id: u64, permissions: Permissions) -> Role {
        Role {
            color: 0,
            colors: twilight_model::guild::RoleColors {
                primary_color: 0,
                secondary_color: None,
                tertiary_color: None,
            },
            flags: RoleFlags::empty(),
            hoist: false,
            icon: None,
            id: Id::new(id),
            managed: false,
            mentionable: false,
            name: format!("role-{id}"),
            permissions,
            position: 0,
            tags: None,
            unicode_emoji: None,
        }
    }

    fn make_channel(
        id: u64,
        guild_id: u64,
        kind: ChannelType,
        parent_id: Option<u64>,
        overwrites: Option<Vec<PermissionOverwrite>>,
    ) -> Channel {
        Channel {
            application_id: None,
            applied_tags: None,
            available_tags: None,
            bitrate: None,
            default_auto_archive_duration: None,
            default_forum_layout: None,
            default_reaction_emoji: None,
            default_sort_order: None,
            default_thread_rate_limit_per_user: None,
            flags: None,
            guild_id: Some(Id::new(guild_id)),
            icon: None,
            id: Id::new(id),
            invitable: None,
            kind,
            last_message_id: None,
            last_pin_timestamp: None,
            managed: None,
            member: None,
            member_count: None,
            message_count: None,
            name: Some(format!("chan-{id}")),
            newly_created: None,
            nsfw: None,
            owner_id: None,
            parent_id: parent_id.map(Id::new),
            permission_overwrites: overwrites,
            position: None,
            rate_limit_per_user: None,
            recipients: None,
            rtc_region: None,
            thread_metadata: None,
            topic: None,
            total_message_sent: None,
            user_limit: None,
            video_quality_mode: None,
        }
    }

    fn make_cache_with_bot(
        guild_id: u64,
        bot_id: u64,
        everyone_perms: Permissions,
        channels: Vec<Channel>,
    ) -> Cache {
        let cache = Cache::new();
        let guild = Guild {
            afk_channel_id: None,
            afk_timeout: AfkTimeout::FIFTEEN_MINUTES,
            application_id: None,
            approximate_member_count: None,
            approximate_presence_count: None,
            banner: None,
            channels,
            default_message_notifications: DefaultMessageNotificationLevel::Mentions,
            description: None,
            discovery_splash: None,
            emojis: Vec::new(),
            explicit_content_filter: ExplicitContentFilter::AllMembers,
            features: Vec::new(),
            guild_scheduled_events: Vec::new(),
            icon: None,
            id: Id::new(guild_id),
            joined_at: None,
            large: false,
            max_members: None,
            max_presences: None,
            max_stage_video_channel_users: None,
            max_video_channel_users: None,
            member_count: None,
            members: Vec::new(),
            mfa_level: MfaLevel::None,
            name: "test-guild".to_owned(),
            nsfw_level: NSFWLevel::Default,
            owner_id: Id::new(999_999),
            owner: None,
            permissions: None,
            preferred_locale: "en-US".to_owned(),
            premium_progress_bar_enabled: false,
            premium_subscription_count: None,
            premium_tier: PremiumTier::None,
            presences: Vec::new(),
            public_updates_channel_id: None,
            roles: vec![make_role(guild_id, everyone_perms)],
            rules_channel_id: None,
            safety_alerts_channel_id: None,
            splash: None,
            stage_instances: Vec::new(),
            stickers: Vec::new(),
            system_channel_flags: SystemChannelFlags::empty(),
            system_channel_id: None,
            threads: Vec::new(),
            unavailable: Some(false),
            vanity_url_code: None,
            verification_level: VerificationLevel::None,
            voice_states: Vec::new(),
            widget_channel_id: None,
            widget_enabled: None,
        };
        cache.update(&Event::GuildCreate(Box::new(GuildCreate::Available(guild))));
        cache.update(&Event::MemberAdd(Box::new(MemberAdd {
            guild_id: Id::new(guild_id),
            member: Member {
                avatar: None,
                avatar_decoration_data: None,
                banner: None,
                communication_disabled_until: None,
                deaf: false,
                flags: MemberFlags::empty(),
                joined_at: Some(Timestamp::from_secs(1_700_000_000).unwrap()),
                mute: false,
                nick: None,
                pending: false,
                premium_since: None,
                roles: Vec::new(),
                user: User {
                    accent_color: None,
                    avatar: None,
                    avatar_decoration: None,
                    avatar_decoration_data: None,
                    banner: None,
                    bot: true,
                    discriminator: 0,
                    email: None,
                    flags: None,
                    global_name: None,
                    id: Id::new(bot_id),
                    locale: None,
                    mfa_enabled: None,
                    name: "bot".to_owned(),
                    premium_type: None,
                    primary_guild: None,
                    public_flags: None,
                    system: None,
                    verified: None,
                },
            },
        })));
        cache
    }

    #[test]
    fn thread_uses_send_messages_in_threads_and_inherits_parent_overwrites() {
        let guild_id = 100;
        let bot_id = 200;
        let parent_id = 300;
        let thread_id = 301;

        let parent = make_channel(
            parent_id,
            guild_id,
            ChannelType::GuildForum,
            None,
            Some(vec![PermissionOverwrite {
                allow: Permissions::SEND_MESSAGES_IN_THREADS | Permissions::EMBED_LINKS,
                deny: Permissions::SEND_MESSAGES,
                id: Id::new(guild_id),
                kind: PermissionOverwriteType::Role,
            }]),
        );
        let thread = make_channel(
            thread_id,
            guild_id,
            ChannelType::PublicThread,
            Some(parent_id),
            None,
        );

        let cache = make_cache_with_bot(
            guild_id,
            bot_id,
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES | Permissions::EMBED_LINKS,
            vec![parent],
        );
        cache.update(&Event::ChannelCreate(Box::new(ChannelCreate(thread))));

        assert!(cache.is_thread_channel(Id::new(thread_id)));
        assert_eq!(
            cache.thread_parent_id(Id::new(thread_id)),
            Some(Id::new(parent_id))
        );

        let perms = cache.get_channel_permissions(
            Id::new(bot_id),
            Id::new(thread_id),
            Some(Id::new(guild_id)),
        );
        let req = cache.required_send_permissions(Id::new(thread_id));
        assert!(perms.contains(req));
        assert!(perms.contains(Permissions::EMBED_LINKS));
    }

    #[test]
    fn hidden_channel_denying_view_returns_empty_permissions() {
        let guild_id = 100;
        let bot_id = 200;
        let hidden_id = 400;

        let hidden = make_channel(
            hidden_id,
            guild_id,
            ChannelType::GuildText,
            None,
            Some(vec![PermissionOverwrite {
                allow: Permissions::empty(),
                deny: Permissions::VIEW_CHANNEL,
                id: Id::new(guild_id),
                kind: PermissionOverwriteType::Role,
            }]),
        );

        let cache = make_cache_with_bot(
            guild_id,
            bot_id,
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES | Permissions::EMBED_LINKS,
            vec![hidden],
        );

        let perms = cache.get_channel_permissions(
            Id::new(bot_id),
            Id::new(hidden_id),
            Some(Id::new(guild_id)),
        );
        assert!(perms.is_empty());
        assert!(!perms.contains(cache.required_send_permissions(Id::new(hidden_id))));
    }
}
