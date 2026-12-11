//! Narrow, provisional sanitized RuntimeError streams for Macho ErrorResponse.
//!
//! The target's exception wrapper uses `DumpsSanitized` and passes its result
//! as the first tuple item. The object shape is cross-checked against the 2014
//! Carbon serializer and CPython 2.7.1, not yet against a native wire capture.
//! No inbound object is executed and no private error text is accepted here.
use crate::{Graph, Limits, Result, Value, encode_legacy};

/// Deliberately fixed public messages; private error details stay server-side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicError {
    BadRequest,
    Unavailable,
    PermissionDenied,
    Busy,
    InternalError,
}

/// Fixed keys observed in build360229's skill/queue/remap callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserErrorCode {
    QueueTooLong,
    QueueTooManySkills,
    QueueSkillAlreadyPresent,
    QueueSkillNotUploaded,
    QueuePreviouslyTrained,
    QueuePastMaximum,
    QueueLevelsOutOfOrder,
    QueuePrerequisites,
    AccountAlreadyTraining,
    RespecTooSoon,
    RespecAttributesTooLow,
    RespecAttributesTooHigh,
    RespecAttributesMisallocated,
    InventoryTrashPartial,
    ReprocessingPartial,
    CertificateAlreadyGranted,
    CertificateSkillPrerequisitesNotMet,
    CertificateCertPrerequisitesNotMet,
    CertificateNotOwned,
    PilotLicenseConfirmation,
    PilotLicenseNonexpiring,
    MailNpcCorporation,
    NotEnoughMoney,
    InsuranceAlreadyInsured,
    AssembleShipsOnly,
    AssembleOwnShipsOnly,
    AssembleShipInStation,
    RepackageItemType,
    RepackageItemLocation,
    RepackageDamagedItem,
    StoreOfferNotAvailable,
    MoveActiveShip,
    MoveInsideItself,
    MoveAssembledShip,
    MoveContainerUnsuitable,
    MoveNotAContainer,
    MoveItemChanged,
    MoveMergeeChanged,
    MoveSingletonMerge,
    SplitNotInHangar,
    SplitQuantity,
    NotEnoughCargoSpace,
    SlashError,
    CustomInfo,
    /// Any other message the client's own table defines, named by its key.
    Named(&'static str),
}
impl UserErrorCode {
    fn key(self) -> &'static [u8] {
        match self {
            Self::CustomInfo => b"CustomInfo",
            Self::QueueTooLong => b"QueueTooLong",
            Self::QueueTooManySkills => b"QueueTooManySkills",
            Self::QueueSkillAlreadyPresent => b"QueueSkillAlreadyPresent",
            Self::QueueSkillNotUploaded => b"QueueSkillNotUploaded",
            Self::QueuePreviouslyTrained => b"QueueCannotTrainPreviouslyTrainedSkills",
            Self::QueuePastMaximum => b"QueueCannotTrainPastMaximumLevel",
            Self::QueueLevelsOutOfOrder => b"QueueCannotPlaceSkillLevelsOutOfOrder",
            Self::QueuePrerequisites => b"QueuePrerequisitesNotMet",
            Self::AccountAlreadyTraining => b"UserAlreadyHasSkillInTraining",
            Self::RespecTooSoon => b"RespecTooSoon",
            Self::RespecAttributesTooLow => b"RespecAttributesTooLow",
            Self::RespecAttributesTooHigh => b"RespecAttributesTooHigh",
            Self::RespecAttributesMisallocated => b"RespecAttributesMisallocated",
            Self::InventoryTrashPartial => b"CustomInfo",
            Self::ReprocessingPartial => b"CustomInfo",
            Self::CertificateAlreadyGranted => b"CertificateAlreadyGranted",
            Self::CertificateSkillPrerequisitesNotMet => b"CertificateSkillPrerequisitesNotMet",
            Self::CertificateCertPrerequisitesNotMet => b"CertificateCertPrerequisitesNotMet",
            Self::CertificateNotOwned => b"CertificateNotOwned",
            Self::PilotLicenseConfirmation => b"28DaysConfirmApplyServer",
            Self::PilotLicenseNonexpiring => b"CustomInfo",
            Self::MailNpcCorporation => b"EvemailCantSendToNPCCorp",
            Self::NotEnoughMoney => b"NotEnoughMoney",
            Self::InsuranceAlreadyInsured => b"InsureShipFailedSingleContract",
            Self::AssembleShipsOnly => b"AssembleShipsOnly",
            Self::AssembleOwnShipsOnly => b"AssembleOwnShipsOnly",
            Self::AssembleShipInStation => b"AssembleShipInStation",
            Self::RepackageItemType => b"CanNotUnassembleThisItemType",
            Self::RepackageItemLocation => b"CanNotUnassembleInThisItemLoc",
            Self::RepackageDamagedItem => b"CantRepackageDamagedItem",
            Self::StoreOfferNotAvailable => b"OfferNotAvailableNow",
            Self::MoveActiveShip => b"CantMoveActiveShip",
            Self::MoveInsideItself => b"CannotPlaceItemInsideItself",
            Self::MoveAssembledShip => b"AssembledShipsDontFitInCargo",
            Self::MoveContainerUnsuitable => b"CargoContainerUnsuitableForItem",
            Self::MoveNotAContainer => b"ItemNotContainer",
            Self::MoveItemChanged => b"ContainerAddFailedItemChanged",
            Self::MoveMergeeChanged => b"ContainerAddFailedMergeeChanged",
            Self::MoveSingletonMerge => b"CannotMergeSingletonItems",
            Self::SplitNotInHangar => b"CannotSplitStackNotInHangar",
            Self::SplitQuantity => b"ConSplitStackIllegalQty",
            Self::NotEnoughCargoSpace => b"NotEnoughCargoSpace",
            Self::SlashError => b"SlashError",
            Self::Named(key) => key.as_bytes(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserErrorArgs {
    InsuranceOwner {
        owner_id: u64,
    },
    InsufficientIsk {
        balance_minor: i64,
        amount_minor: i64,
    },
    None,
    QueueLimit {
        maximum: u32,
    },
    Prerequisite {
        skill_type: u32,
        level: u8,
    },
    TypeName {
        type_id: u32,
    },
    /// A type and the first `count` of the skills it requires that are missing, as
    /// the client's own CheckSkillRequirementsForType raises them: `item`, `skillCount`
    /// and `requiredSkills`, sent as UE_TYPEIDL (01750:3746) so the client lists the
    /// names itself (00682.py:182).
    SkillPrerequisites {
        item: u32,
        skills: [u32; 3],
        count: u8,
    },
    /// Two type names a message reads by name (OnlyOneBoosterActive: typeName and
    /// typeName2), each sent as the client's type-name reference.
    TypeNames {
        names: [&'static str; 2],
        type_ids: [u32; 2],
    },
    RespecTime {
        filetime: u64,
    },
    TrashPartial {
        destroyed: u32,
        total: u32,
    },
    ReprocessingPartial {
        consumed: u32,
        total: u32,
        delivered_stacks: u32,
    },
    /// Hundredths of a cubic metre, so the error stays comparable.
    Space {
        volume_centi: u64,
        available_centi: u64,
    },
    /// Fixed server text, never built from caller input.
    Reason(&'static str),
    /// A command's configured positive count limit.
    CountRange { subject: &'static str, max: u32 },
    /// A confirmation that names what something will cost.
    Cost {
        minor: i64,
    },
    Count {
        name: &'static str,
        value: i64,
    },
    /// Two whole numbers a message reads by name, as `{have}` and `{max}`.
    Counts {
        names: [&'static str; 2],
        values: [i64; 2],
    },
    /// One ISK figure under every name a message may read it by.
    Amount {
        names: &'static [&'static str],
        minor: i64,
    },
    Info(&'static str),
    /// A message's own named parameters, each in the form its token reads
    /// (see `MessageParam`).
    Params(MessageParams),
}
/// One message parameter, in the form the message's token reads it. A token
/// written `{[item]x.name}` or `{[numeric]x}` takes a bare number; a plain `{x}`
/// takes a localization reference: `(UE_TYPEID, typeID)` or `(UE_GROUPID,
/// groupID)` (01750:3744, 3748; the client's own form, 00260:305, 00260:378).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageParam {
    Int(i64),
    /// An f64 kept as its bits, so the error stays comparable.
    Float(u64),
    Type(u32),
    Group(u32),
    /// `(UE_OWNERID, ownerID)`: the client shows the owner's name (00682:175).
    Owner(u64),
    /// Fixed server text, never built from caller input.
    Text(&'static str),
    /// `(UE_TIME, ticks)` holding a duration in 100 ns ticks: `fmtMapping[UE_TIME]`
    /// is `FmtDate(value, 'nl')` (00808:209), which writes any value below the year
    /// 1800 as an interval, "2 minutes 5 seconds" (`FormatTimeIntervalWritten`,
    /// 00889:51-71); a real date would read as a time of day.
    Interval(u64),
}
impl MessageParam {
    pub fn float(value: f64) -> Self {
        Self::Float(value.to_bits())
    }
}
/// At most this many parameters (the most any fitting message takes is five).
pub const MAX_MESSAGE_PARAMS: usize = 6;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageParams {
    fields: [(&'static str, MessageParam); MAX_MESSAGE_PARAMS],
    count: u8,
}
impl MessageParams {
    pub fn new(fields: &[(&'static str, MessageParam)]) -> Result<Self> {
        if fields.len() > MAX_MESSAGE_PARAMS {
            return Err(crate::Error::Invalid("too many message parameters"));
        }
        let mut all = [("", MessageParam::Int(0)); MAX_MESSAGE_PARAMS];
        all[..fields.len()].copy_from_slice(fields);
        Ok(Self { fields: all, count: fields.len() as u8 })
    }
    pub fn fields(&self) -> &[(&'static str, MessageParam)] {
        &self.fields[..usize::from(self.count)]
    }
    fn valid(&self) -> bool {
        let valid_id = |id: u32| (1..=i32::MAX as u32).contains(&id);
        self.fields().iter().all(|(name, value)| {
            !name.is_empty()
                && match value {
                    MessageParam::Float(bits) => f64::from_bits(*bits).is_finite(),
                    MessageParam::Type(id) | MessageParam::Group(id) => valid_id(*id),
                    MessageParam::Owner(id) => (1..=i64::MAX as u64).contains(id),
                    MessageParam::Interval(ticks) => (1..CLIENT_YEAR_1800).contains(ticks),
                    MessageParam::Int(_) | MessageParam::Text(_) => true,
                }
        })
    }
}
/// Target `const.UE_OWNERID`, `const.UE_TYPEID` and `const.UE_GROUPID` (01750:3742,
/// 3744, 3748).
const UE_OWNERID: i64 = 2;
const UE_TYPEID: i64 = 4;
const UE_GROUPID: i64 = 7;
/// Target `const.UE_TIME` (01209:264).
const UE_TIME: i64 = 16;
/// `FmtDate`'s `year1800`, `const.YEAR365 * 199` ticks (00889:58): below it a value
/// is an interval.
const CLIENT_YEAR_1800: u64 = 199 * 365 * 24 * 3_600 * 10_000_000;
/// Opaque validated public error. No caller-supplied text/global/key is encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserError {
    code: UserErrorCode,
    args: UserErrorArgs,
}
impl UserError {
    pub fn new(code: UserErrorCode, args: UserErrorArgs) -> Result<Self> {
        let valid_id = |id: u32| (1..=i32::MAX as u32).contains(&id);
        let valid = match (code, args) {
            (
                UserErrorCode::InsuranceAlreadyInsured,
                UserErrorArgs::InsuranceOwner { owner_id },
            ) => (1..=i64::MAX as u64).contains(&owner_id),
            (
                UserErrorCode::ReprocessingPartial,
                UserErrorArgs::ReprocessingPartial {
                    consumed,
                    total,
                    delivered_stacks,
                },
            ) => consumed > 0 && consumed <= total && total <= 65_536 && delivered_stacks <= 65_536,
            (
                UserErrorCode::InventoryTrashPartial,
                UserErrorArgs::TrashPartial { destroyed, total },
            ) => destroyed > 0 && destroyed <= total && total <= 65_536,
            (UserErrorCode::QueueTooManySkills, UserErrorArgs::QueueLimit { maximum }) => {
                (1..=50).contains(&maximum)
            }
            (
                UserErrorCode::QueuePrerequisites,
                UserErrorArgs::Prerequisite { skill_type, level },
            ) => valid_id(skill_type) && level <= 5,
            (UserErrorCode::QueuePastMaximum, UserErrorArgs::TypeName { type_id }) => {
                valid_id(type_id)
            }
            (UserErrorCode::RespecTooSoon, UserErrorArgs::RespecTime { filetime }) => {
                (1..=i64::MAX as u64).contains(&filetime)
            }
            (
                UserErrorCode::QueueTooLong
                | UserErrorCode::QueueSkillAlreadyPresent
                | UserErrorCode::QueueSkillNotUploaded
                | UserErrorCode::QueuePreviouslyTrained
                | UserErrorCode::QueueLevelsOutOfOrder
                | UserErrorCode::AccountAlreadyTraining
                | UserErrorCode::RespecAttributesTooLow
                | UserErrorCode::RespecAttributesTooHigh
                | UserErrorCode::RespecAttributesMisallocated
                | UserErrorCode::CertificateAlreadyGranted
                | UserErrorCode::CertificateSkillPrerequisitesNotMet
                | UserErrorCode::CertificateCertPrerequisitesNotMet
                | UserErrorCode::CertificateNotOwned
                | UserErrorCode::AssembleShipsOnly
                | UserErrorCode::AssembleOwnShipsOnly
                | UserErrorCode::AssembleShipInStation
                | UserErrorCode::RepackageItemType
                | UserErrorCode::RepackageItemLocation
                | UserErrorCode::RepackageDamagedItem
                | UserErrorCode::StoreOfferNotAvailable
                | UserErrorCode::MoveActiveShip
                | UserErrorCode::MoveInsideItself
                | UserErrorCode::MoveAssembledShip
                | UserErrorCode::MoveNotAContainer
                | UserErrorCode::MoveItemChanged
                | UserErrorCode::MoveMergeeChanged
                | UserErrorCode::MoveSingletonMerge
                | UserErrorCode::SplitNotInHangar
                | UserErrorCode::SplitQuantity,
                UserErrorArgs::None,
            ) => true,
            (UserErrorCode::NotEnoughCargoSpace, UserErrorArgs::Space { .. }) => true,
            // Sent with the tokens their text reads; without them
            // only where the types are unknown (and the fitting service's own).
            (
                UserErrorCode::MoveContainerUnsuitable
                | UserErrorCode::MoveItemChanged
                | UserErrorCode::MoveMergeeChanged,
                UserErrorArgs::Params(params),
            ) => params.valid(),
            (UserErrorCode::SlashError, UserErrorArgs::Reason(_)) => true,
            (UserErrorCode::SlashError, UserErrorArgs::CountRange { subject, max }) => {
                !subject.is_empty() && max > 0
            }
            (UserErrorCode::Named(_), UserErrorArgs::TypeNames { type_ids, .. }) => {
                type_ids.iter().all(|id| valid_id(*id))
            }
            (UserErrorCode::Named(_), UserErrorArgs::SkillPrerequisites { item, skills, count }) => {
                valid_id(item)
                    && (1..=skills.len()).contains(&usize::from(count))
                    && skills[..usize::from(count)].iter().all(|id| valid_id(*id))
            }
            (
                UserErrorCode::Named(_),
                UserErrorArgs::None
                | UserErrorArgs::Reason(_)
                | UserErrorArgs::Cost { .. }
                | UserErrorArgs::Count { .. }
                | UserErrorArgs::Counts { .. }
                | UserErrorArgs::Amount { .. },
            ) => true,
            (UserErrorCode::Named(_), UserErrorArgs::Params(params)) => params.valid(),
            (UserErrorCode::CustomInfo, UserErrorArgs::Info(_)) => true,
            (UserErrorCode::PilotLicenseConfirmation, UserErrorArgs::None) => true,
            (UserErrorCode::PilotLicenseNonexpiring, UserErrorArgs::None) => true,
            (UserErrorCode::MailNpcCorporation, UserErrorArgs::None) => true,
            (
                UserErrorCode::NotEnoughMoney,
                UserErrorArgs::InsufficientIsk {
                    balance_minor,
                    amount_minor,
                },
            ) => {
                balance_minor >= 0
                    && amount_minor > balance_minor
                    && amount_minor <= (1i64 << 53) - 1
            }
            _ => false,
        };
        if !valid {
            return Err(crate::Error::Invalid("invalid public user error arguments"));
        }
        Ok(Self { code, args })
    }
}

/// A message's parameters as the client's `dict` entries (key, value), appended to
/// `graph`: typed values as `(UE_*, id)` references the client formats itself
/// (00682:173-193). The one encoding for a `UserError` and for an `(msgKey, dict)`
/// pair sent in a notification.
pub fn message_param_entries(graph: &mut Graph, params: &MessageParams) -> Vec<(usize, usize)> {
    use crate::push as put;
    params
        .fields()
        .iter()
        .map(|(name, value)| {
            let value = match *value {
                MessageParam::Int(v) => Value::Int(v),
                MessageParam::Float(bits) => Value::Float(f64::from_bits(bits)),
                MessageParam::Text(text) => Value::Unicode(text.to_owned()),
                MessageParam::Owner(id) | MessageParam::Interval(id) => {
                    let marker = if matches!(value, MessageParam::Owner(_)) { UE_OWNERID } else { UE_TIME };
                    let marker = put(graph, Value::Int(marker));
                    let id = put(graph, Value::Int(id as i64));
                    Value::Tuple(vec![marker, id])
                }
                MessageParam::Type(id) | MessageParam::Group(id) => {
                    let marker = if matches!(value, MessageParam::Type(_)) { UE_TYPEID } else { UE_GROUPID };
                    let marker = put(graph, Value::Int(marker));
                    let id = put(graph, Value::Int(i64::from(id)));
                    Value::Tuple(vec![marker, id])
                }
            };
            let key = put(graph, Value::Bytes(name.as_bytes().to_vec()));
            (key, put(graph, value))
        })
        .collect()
}
fn user_error_graph(error: UserError) -> Graph {
    use crate::push as put;
    fn field(graph: &mut Graph, key: &[u8], value: Value) -> (usize, usize) {
        let key = put(graph, Value::Bytes(key.to_vec()));
        let value = put(graph, value);
        (key, value)
    }
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    // Target class lives in ccp_exceptions (01102); its __guid__ names no module
    // the client can resolve, so a global of exceptions.UserError fails to unmarshal.
    let class = put(
        &mut graph,
        Value::Global(b"ccp_exceptions.UserError".to_vec()),
    );
    let message = put(&mut graph, Value::Bytes(error.code.key().to_vec()));
    let fields = match error.args {
        UserErrorArgs::InsuranceOwner { owner_id } => {
            // Target 01750 defines UE_OWNERID=2; 00666 forwards ownerName to eve.Message.
            let marker = put(&mut graph, Value::Int(2));
            let owner = put(&mut graph, Value::Int(owner_id as i64));
            Some(vec![field(&mut graph, b"ownerName", Value::Tuple(vec![marker, owner]))])
        },
        UserErrorArgs::InsufficientIsk { balance_minor, amount_minor } => Some(vec![field(&mut graph,b"balance",Value::Float(balance_minor as f64/100.0)),field(&mut graph,b"amount",Value::Float(amount_minor as f64/100.0))]),
        UserErrorArgs::ReprocessingPartial {
            consumed,
            total,
            delivered_stacks,
        } => Some(vec![field(
            &mut graph,
            b"info",
            Value::Unicode(format!(
                "Processed {consumed} of {total} input stacks and delivered {delivered_stacks} material stacks. Completed changes are permanent. Some material delivery may still be pending. Reopen the Reprocessing Plant to resume safely."
            )),
        )]),
        UserErrorArgs::TrashPartial { destroyed, total } => Some(vec![field(
            &mut graph,
            b"info",
            Value::Unicode(format!(
                "Trashed {destroyed} of {total} selected items. Completed changes are permanent. The operation stopped before its final confirmation. Refresh your inventory before retrying."
            )),
        )]),
        UserErrorArgs::None if error.code == UserErrorCode::PilotLicenseConfirmation => Some(vec![field(
            &mut graph,
            b"info",
            Value::Unicode("This consumes one Pilot's License Extension and adds 30 days to your account. You will need to reconnect after applying it.".into()),
        )]),
        UserErrorArgs::None if error.code == UserErrorCode::PilotLicenseNonexpiring => Some(vec![field(
            &mut graph,
            b"info",
            Value::Unicode("This account does not expire, so a Pilot's License Extension cannot add time to it. The item has not been consumed.".into()),
        )]),
        UserErrorArgs::None => None,
        UserErrorArgs::Count { name, value } => Some(vec![field(
            &mut graph, name.as_bytes(), Value::Int(value),
        )]),
        UserErrorArgs::Counts { names, values } => Some(
            names
                .iter()
                .zip(values)
                .map(|(name, value)| field(&mut graph, name.as_bytes(), Value::Int(value)))
                .collect(),
        ),
        UserErrorArgs::Cost { minor } => Some(vec![field(
            &mut graph,
            b"cost",
            Value::Float(minor as f64 / 100.0),
        )]),
        UserErrorArgs::Amount { names, minor } => Some(
            names
                .iter()
                .map(|name| field(&mut graph, name.as_bytes(), Value::Float(minor as f64 / 100.0)))
                .collect(),
        ),
        UserErrorArgs::Info(info) => Some(vec![field(&mut graph, b"info", Value::Unicode(info.to_owned()))]),
        UserErrorArgs::Params(params) => Some(message_param_entries(&mut graph, &params)),
        UserErrorArgs::Reason(reason) => Some(vec![field(
            &mut graph,
            b"reason",
            Value::Unicode(reason.to_owned()),
        )]),
        UserErrorArgs::CountRange { subject, max } => Some(vec![field(
            &mut graph,
            b"reason",
            Value::Unicode(format!("{subject} must be between 1 and {max}.")),
        )]),
        UserErrorArgs::Space { volume_centi, available_centi } => Some(vec![
            field(&mut graph, b"volume", Value::Float(volume_centi as f64 / 100.0)),
            field(&mut graph, b"available", Value::Float(available_centi as f64 / 100.0)),
        ]),
        UserErrorArgs::QueueLimit { maximum } => Some(vec![field(
            &mut graph,
            b"num",
            Value::Int(i64::from(maximum)),
        )]),
        UserErrorArgs::Prerequisite { skill_type, level } => Some(vec![
            field(&mut graph, b"skill", Value::Int(i64::from(skill_type))),
            field(&mut graph, b"level", Value::Int(i64::from(level))),
        ]),
        UserErrorArgs::RespecTime { filetime } => Some(vec![field(
            &mut graph,
            b"nextTime",
            Value::Int(filetime as i64),
        )]),
        UserErrorArgs::SkillPrerequisites { item, skills, count } => {
            // const.UE_TYPEIDL (01750:3746).
            let marker = put(&mut graph, Value::Int(29));
            let ids = skills[..usize::from(count)]
                .iter()
                .map(|id| put(&mut graph, Value::Int(i64::from(*id))))
                .collect();
            let ids = put(&mut graph, Value::List(ids));
            Some(vec![
                field(&mut graph, b"item", Value::Int(i64::from(item))),
                field(&mut graph, b"skillCount", Value::Int(i64::from(count))),
                field(&mut graph, b"requiredSkills", Value::Tuple(vec![marker, ids])),
            ])
        }
        UserErrorArgs::TypeNames { names, type_ids } => Some(
            names
                .iter()
                .zip(type_ids)
                .map(|(name, type_id)| {
                    let marker = put(&mut graph, Value::Int(4));
                    let id = put(&mut graph, Value::Int(i64::from(type_id)));
                    field(&mut graph, name.as_bytes(), Value::Tuple(vec![marker, id]))
                })
                .collect(),
        ),
        UserErrorArgs::TypeName { type_id } => {
            // Target00682:147 installs TYPEID=const.UE_TYPEID;01750:3744
            // defines4. This tuple is localization metadata, not a string.
            let marker = put(&mut graph, Value::Int(4));
            let id = put(&mut graph, Value::Int(i64::from(type_id)));
            Some(vec![field(
                &mut graph,
                b"typeName",
                Value::Tuple(vec![marker, id]),
            )])
        }
    };
    let mut arguments = vec![message];
    if let Some(fields) = fields {
        arguments.push(put(&mut graph, Value::Dict(fields)));
    }
    // Target01102.__init__ reconstructs msg,dict,args from exactly these
    // constructor arguments. No arbitrary exception state is required.
    let arguments = put(&mut graph, Value::Tuple(arguments));
    let constructor = put(&mut graph, Value::Tuple(vec![class, arguments]));
    graph.root = put(
        &mut graph,
        Value::Reduce {
            data: constructor,
            list: vec![],
            dict: vec![],
        },
    );
    graph
}
/// Source-shaped exception constructor stream, never executable inbound data.
pub fn user_error(error: UserError) -> Result<Vec<u8>> {
    encode_legacy(
        &user_error_graph(error),
        Limits {
            bytes: 2048,
            nodes: 64,
            depth: 12,
            container_items: 16,
            shared: 64,
        },
    )
}
/// Wrapped exception payload for Macho ErrorResponse code2.
pub fn user_error_payload(error: UserError) -> Result<Graph> {
    Ok(Graph {
        root: 1,
        nodes: vec![Value::Bytes(user_error(error)?), Value::Tuple(vec![0])],
    })
}

impl PublicError {
    fn message(self) -> &'static [u8] {
        match self {
            Self::BadRequest => b"Bad request",
            Self::Unavailable => b"Service unavailable",
            Self::PermissionDenied => b"Permission denied",
            Self::Busy => b"Server busy",
            Self::InternalError => b"Internal server error",
        }
    }
}

const EXCEPTION_LIMITS: Limits = Limits {
    bytes: 1024,
    nodes: 16,
    depth: 8,
    container_items: 8,
    shared: 8,
};

fn encode_error(error: PublicError, limits: Limits) -> Result<Vec<u8>> {
    // BaseException.__reduce__ gives (type, args), with no state for this
    // newly created exception. The encoder writes empty list/dict iterators.
    let graph = Graph {
        root: 4,
        nodes: vec![
            Value::Global(b"exceptions.RuntimeError".to_vec()),
            Value::Bytes(error.message().to_vec()),
            Value::Tuple(vec![1]),
            Value::Tuple(vec![0, 2]),
            Value::Reduce {
                data: 3,
                list: vec![],
                dict: vec![],
            },
        ],
    };
    encode_legacy(&graph, limits)
}

/// Encode a fresh RuntimeError with one fixed public byte-string argument.
pub fn runtime_error(error: PublicError) -> Result<Vec<u8>> {
    encode_error(error, EXCEPTION_LIMITS)
}

/// Graph for the wrapped-exception payload: `(serialized_exception,)`.
/// Use as the payload of a Macho ErrorResponse with code 2. Packet addressing
/// and the original command must be derived from the authenticated request.
pub fn wrapped_payload(error: PublicError) -> Result<Graph> {
    Ok(Graph {
        root: 1,
        nodes: vec![Value::Bytes(runtime_error(error)?), Value::Tuple(vec![0])],
    })
}

/// `objectCaching.CacheOK` (00880:128), which tells a client its cached copy of a
/// method call is still current (00494:444). It reduces like any exception, with the
/// class's own default message. The client catches it around the call (00764:242).
pub fn cache_ok_payload() -> Result<Graph> {
    let graph = Graph {
        root: 4,
        nodes: vec![
            Value::Global(b"objectCaching.CacheOK".to_vec()),
            Value::Bytes(b"CacheOK".to_vec()),
            Value::Tuple(vec![1]),
            Value::Tuple(vec![0, 2]),
            Value::Reduce {
                data: 3,
                list: vec![],
                dict: vec![],
            },
        ],
    };
    Ok(Graph {
        root: 1,
        nodes: vec![
            Value::Bytes(encode_legacy(&graph, EXCEPTION_LIMITS)?),
            Value::Tuple(vec![0]),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, decode};

    #[test]
    fn target_user_error_constructor_and_localized_type_argument() {
        let error = UserError::new(UserErrorCode::QueueTooLong, UserErrorArgs::None).unwrap();
        let mut expected = vec![0x7e, 5, 0, 0, 0, 0x62, 0x54, 2, 0x42, 24];
        expected.extend_from_slice(b"ccp_exceptions.UserError");
        expected.extend_from_slice(&[0x54, 1, 0x53, 12]);
        expected.extend_from_slice(b"QueueTooLong");
        expected.extend_from_slice(&[45, 45]);
        for n in 1_u32..=5 {
            expected.extend_from_slice(&n.to_le_bytes());
        }
        assert_eq!(user_error(error).unwrap(), expected);
        let error = UserError::new(
            UserErrorCode::QueuePastMaximum,
            UserErrorArgs::TypeName { type_id: 3327 },
        )
        .unwrap();
        let graph = decode(&user_error(error).unwrap(), Limits::default()).unwrap();
        let Value::Reduce { data, .. } = &graph.nodes[graph.root] else {
            panic!("expected constructor reduction")
        };
        let Value::Tuple(constructor) = &graph.nodes[*data] else {
            panic!("expected constructor tuple")
        };
        assert!(
            matches!(&graph.nodes[constructor[0]],Value::Global(name)if name==b"ccp_exceptions.UserError")
        );
        let Value::Tuple(args) = &graph.nodes[constructor[1]] else {
            panic!("expected arguments")
        };
        assert_eq!(args.len(), 2);
        let Value::Dict(fields) = &graph.nodes[args[1]] else {
            panic!("expected localization dictionary")
        };
        assert_eq!(fields.len(), 1);
        assert!(matches!(&graph.nodes[fields[0].0],Value::Bytes(name)if name==b"typeName"));
        let Value::Tuple(type_name) = &graph.nodes[fields[0].1] else {
            panic!("expected TYPEID marker pair")
        };
        assert!(matches!(graph.nodes[type_name[0]], Value::Int(4)));
        assert!(matches!(graph.nodes[type_name[1]], Value::Int(3327)));
        assert!(
            UserError::new(
                UserErrorCode::QueueTooLong,
                UserErrorArgs::RespecTime { filetime: 1 }
            )
            .is_err()
        );
        assert!(
            UserError::new(
                UserErrorCode::QueueTooManySkills,
                UserErrorArgs::QueueLimit { maximum: 51 }
            )
            .is_err()
        );
        assert!(
            UserError::new(
                UserErrorCode::RespecTooSoon,
                UserErrorArgs::RespecTime { filetime: 0 }
            )
            .is_err()
        );
    }

    #[test]
    fn message_params_carry_numbers_and_localization_references() {
        let params = MessageParams::new(&[
            ("module", MessageParam::Int(462)),
            ("groupName", MessageParam::Group(55)),
            ("moduleName", MessageParam::Type(462)),
            ("require", MessageParam::float(47.5)),
            ("reason", MessageParam::Text("")),
            ("targetname", MessageParam::Owner(90_000_001)),
        ])
        .unwrap();
        let error = UserError::new(
            UserErrorCode::Named("CantFitTooManyByGroup"),
            UserErrorArgs::Params(params),
        )
        .unwrap();
        let graph = decode(&user_error(error).unwrap(), Limits::default()).unwrap();
        let Value::Reduce { data, .. } = &graph.nodes[graph.root] else { panic!("user error") };
        let Value::Tuple(reduction) = &graph.nodes[*data] else { panic!("reduction") };
        let Value::Tuple(args) = &graph.nodes[reduction[1]] else { panic!("arguments") };
        let Value::Dict(fields) = &graph.nodes[args[1]] else { panic!("parameters") };
        assert_eq!(fields.len(), 6);
        assert!(matches!(graph.nodes[fields[0].1], Value::Int(462)));
        let Value::Tuple(group) = &graph.nodes[fields[1].1] else { panic!("group reference") };
        assert!(matches!(graph.nodes[group[0]], Value::Int(7)));
        let Value::Tuple(item) = &graph.nodes[fields[2].1] else { panic!("type reference") };
        assert!(matches!(graph.nodes[item[0]], Value::Int(4)));
        assert!(matches!(graph.nodes[fields[3].1], Value::Float(v) if v == 47.5));
        let Value::Tuple(owner) = &graph.nodes[fields[5].1] else { panic!("owner reference") };
        assert!(matches!((&graph.nodes[owner[0]], &graph.nodes[owner[1]]), (Value::Int(2), Value::Int(90_000_001))));
        let bad = MessageParams::new(&[("total", MessageParam::float(f64::NAN))]).unwrap();
        assert!(UserError::new(UserErrorCode::Named("NotEnoughCpu"), UserErrorArgs::Params(bad)).is_err());
        assert!(MessageParams::new(&[("a", MessageParam::Int(0)); 7]).is_err());
        // A duration is `(UE_TIME, ticks)`, written as an interval below the client's
        // year 1800 (00808:209; 00889:51-71; 01209:264); a date is no interval.
        let late = MessageParams::new(&[("eta", MessageParam::Interval(CLIENT_YEAR_1800))]).unwrap();
        assert!(UserError::new(UserErrorCode::Named("ShpJettisonPending"), UserErrorArgs::Params(late)).is_err());
        let eta = MessageParams::new(&[("eta", MessageParam::Interval(1_250_000_000))]).unwrap();
        let error = UserError::new(UserErrorCode::Named("ShpJettisonPending"), UserErrorArgs::Params(eta)).unwrap();
        let graph = decode(&user_error(error).unwrap(), Limits::default()).unwrap();
        let Value::Reduce { data, .. } = &graph.nodes[graph.root] else { panic!("user error") };
        let Value::Tuple(reduction) = &graph.nodes[*data] else { panic!("reduction") };
        let Value::Tuple(args) = &graph.nodes[reduction[1]] else { panic!("arguments") };
        let Value::Dict(fields) = &graph.nodes[args[1]] else { panic!("parameters") };
        let Value::Tuple(time) = &graph.nodes[fields[0].1] else { panic!("time reference") };
        assert!(matches!((&graph.nodes[time[0]], &graph.nodes[time[1]]), (Value::Int(16), Value::Int(1_250_000_000))));
        // The move refusals carry their tokens, or none when the types are unknown.
        let tokens = MessageParams::new(&[("item", MessageParam::Int(34)), ("container", MessageParam::Int(23))]).unwrap();
        assert!(UserError::new(UserErrorCode::MoveItemChanged, UserErrorArgs::Params(tokens)).is_ok());
        assert!(UserError::new(UserErrorCode::MoveMergeeChanged, UserErrorArgs::None).is_ok());
        let group = MessageParams::new(&[("groupName", MessageParam::Group(12))]).unwrap();
        assert!(UserError::new(UserErrorCode::MoveContainerUnsuitable, UserErrorArgs::Params(group)).is_ok());
        assert!(UserError::new(UserErrorCode::MoveContainerUnsuitable, UserErrorArgs::None).is_err());
    }

    #[test]
    fn insurance_duplicate_provides_owner_to_confirmation() {
        let error = UserError::new(
            UserErrorCode::InsuranceAlreadyInsured,
            UserErrorArgs::InsuranceOwner { owner_id: 9001 },
        )
        .unwrap();
        let graph = decode(&user_error(error).unwrap(), Limits::default()).unwrap();
        let Value::Reduce { data, .. } = &graph.nodes[graph.root] else {
            panic!("expected user error")
        };
        let Value::Tuple(reduction) = &graph.nodes[*data] else {
            panic!("expected reduction")
        };
        let Value::Tuple(args) = &graph.nodes[reduction[1]] else {
            panic!("expected arguments")
        };
        assert!(
            matches!(&graph.nodes[args[0]], Value::Bytes(key) if key == b"InsureShipFailedSingleContract")
        );
        let Value::Dict(fields) = &graph.nodes[args[1]] else {
            panic!("expected owner")
        };
        assert!(matches!(&graph.nodes[fields[0].0], Value::Bytes(key) if key == b"ownerName"));
        let Value::Tuple(owner) = &graph.nodes[fields[0].1] else {
            panic!("expected owner marker")
        };
        assert!(matches!(graph.nodes[owner[0]], Value::Int(2)));
        assert!(matches!(graph.nodes[owner[1]], Value::Int(9001)));
    }

    #[test]
    fn pilot_license_confirmation_contains_the_target_info_argument() {
        let error =
            UserError::new(UserErrorCode::PilotLicenseConfirmation, UserErrorArgs::None).unwrap();
        let graph = decode(&user_error(error).unwrap(), Limits::default()).unwrap();
        let Value::Reduce { data, .. } = &graph.nodes[graph.root] else {
            panic!("expected user error")
        };
        let Value::Tuple(reduction) = &graph.nodes[*data] else {
            panic!("expected reduction")
        };
        let Value::Tuple(args) = &graph.nodes[reduction[1]] else {
            panic!("expected constructor arguments")
        };
        assert!(
            matches!(&graph.nodes[args[0]],Value::Bytes(key) if key==b"28DaysConfirmApplyServer")
        );
        let Value::Dict(fields) = &graph.nodes[args[1]] else {
            panic!("expected localization dictionary")
        };
        assert_eq!(fields.len(), 1);
        assert!(matches!(&graph.nodes[fields[0].0],Value::Bytes(key) if key==b"info"));
        assert!(
            matches!(&graph.nodes[fields[0].1],Value::Unicode(info) if info.contains("30 days") && info.contains("reconnect"))
        );
    }

    #[test]
    fn runtime_error_matches_independent_legacy_grammar_fixture() {
        // Header with five shared objects; REDUCE, tuple(2), GLOBAL name,
        // tuple(1), byte buffer, two empty iterators, and the shared map.
        let mut expected = vec![0x7e, 5, 0, 0, 0, 0x62, 0x54, 2, 0x42, 23];
        expected.extend_from_slice(b"exceptions.RuntimeError");
        expected.extend_from_slice(&[0x54, 1, 0x53, 11]);
        expected.extend_from_slice(b"Bad request");
        expected.extend_from_slice(&[45, 45]);
        for i in 1u32..=5 {
            expected.extend_from_slice(&i.to_le_bytes());
        }
        assert_eq!(runtime_error(PublicError::BadRequest).unwrap(), expected);
        let decoded = decode(&expected, EXCEPTION_LIMITS).unwrap();
        assert!(matches!(decoded.nodes[decoded.root], Value::Reduce { .. }));
    }

    #[test]
    fn payload_contains_only_fixed_message_and_respects_bounds() {
        let errors = [
            PublicError::BadRequest,
            PublicError::Unavailable,
            PublicError::PermissionDenied,
            PublicError::Busy,
            PublicError::InternalError,
        ];
        for error in errors {
            let payload = wrapped_payload(error).unwrap();
            assert!(matches!(&payload.nodes[payload.root], Value::Tuple(items) if items == &[0]));
            assert!(
                matches!(&payload.nodes[0], Value::Bytes(bytes) if bytes.windows(error.message().len()).any(|w| w == error.message()))
            );
        }
        let mut limits = EXCEPTION_LIMITS;
        limits.bytes = 20;
        assert!(matches!(
            encode_error(PublicError::Busy, limits),
            Err(Error::Limit(_))
        ));
        limits = EXCEPTION_LIMITS;
        limits.nodes = 4;
        assert!(matches!(
            encode_error(PublicError::Busy, limits),
            Err(Error::Limit(_))
        ));
    }
}
