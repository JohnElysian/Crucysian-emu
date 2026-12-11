//! The fitting rules (R2-R21), each checked against the pilot's
//! evaluated world. A refusal carries the client's own message key and the
//! parameters its tokens read (`static_cache_1000001` bodies in en-us; a token
//! written `{[item]x.name}` or `{[numeric]x}` takes a number, a plain `{x}` a
//! type or group reference).
use super::racks::{self, slot_count_attribute};
use crate::dogma_service::{CatalogBundle, DogmaWorld};
use anyhow::Result;
use crucysian_domain::flags::{self, Rack};
use crucysian_protocol::exceptions::{
    MessageParam as P, MessageParams, UserError, UserErrorArgs, UserErrorCode,
};
use crucysian_storage::dogma::DockedDogmaSnapshot;

/// Target `const.groupCapsule` (01750:285): a capsule takes no fittings.
const GROUP_CAPSULE: u32 = 29;
/// dgmAttributeTypes used by the rules.
const TURRET_SLOTS_LEFT: u32 = 102;
const LAUNCHER_SLOTS_LEFT: u32 = 101;
const UPGRADE_SLOTS_LEFT: u32 = 1154;
const UPGRADE_LOAD: u32 = 1152;
const UPGRADE_COST: u32 = 1153;
const UPGRADE_CAPACITY: u32 = 1132;
const RIG_SIZE: u32 = 1547;
pub(crate) const SUBSYSTEM_SLOT: u32 = 1366;
const FITS_TO_SHIP_TYPE: u32 = 1380;
const MAX_GROUP_FITTED: u32 = 1544;
/// canFitShipGroup1-4 and canFitShipType1-4 (attribute lists by name, 00110:104-117).
const CAN_FIT_SHIP_GROUPS: [u32; 4] = [1298, 1299, 1300, 1301];
const CAN_FIT_SHIP_TYPES: [u32; 4] = [1302, 1303, 1304, 1305];
/// The device `ModulesNotLoadableInSpace` names: `const.groupShipMaintenanceArray`
/// (01750:569),
/// as `(UE_GROUPID, groupID)` (the value TQ sent is not in the
/// client, so this is a reconstruction).
const SHIP_MAINTENANCE_ARRAY_GROUP: u32 = 363;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FitRefusal {
    InSpace,
    SubsystemInSpace,
    Capsule,
    NotHardware { type_id: u32 },
    WrongRack,
    SlotNotPresent { ship_type: u32 },
    SlotOccupied,
    Skills { type_id: u32, skills: [u32; 3], count: u8 },
    NotThatShip { type_id: u32, ship_type: u32 },
    TooManyByGroup { ship_type: u32, type_id: u32, group: u32, limit: i64, fitted: i64 },
    NoTurretSlots { type_id: u32 },
    NoLauncherSlots { type_id: u32 },
    NoUpgradeSlots { type_id: u32 },
    RigSize { type_id: u32, ship_size: i64, rig_size: i64 },
    Calibration { type_id: u32 },
    SubsystemSlot { type_id: u32 },
    SubsystemShip { type_id: u32, valid_ship: u32, ship_type: u32 },
    FitFailed { group: u32 },
    RigManual,
    Charged,
    CantUnfitSubsystem,
    NoFreeSlots,
    /// The item is no longer where the client saw it.
    ItemChanged,
    ChargeRequiresLauncher,
    IncompatibleCharge { charge_group: u32, module_type: u32, group1: u32 },
    BadAmmoSize { charge_group: u32, size_got: i64, module_group: u32, size_want: i64 },
    ChargesBetweenModules,
    ChargeSpace { capacity: f64, volume: f64 },
    LoadingAlready { charge_type: u32 },
    NotEnoughCharges,
    /// Every module of the weapon bank being loaded is full.
    NoCapacityInGroup,
}
impl FitRefusal {
    pub(crate) fn user_error(self) -> Result<UserError> {
        let named = |key: &'static str, fields: &[(&'static str, P)]| -> Result<UserError> {
            let args = if fields.is_empty() {
                UserErrorArgs::None
            } else {
                UserErrorArgs::Params(MessageParams::new(fields)?)
            };
            Ok(UserError::new(UserErrorCode::Named(key), args)?)
        };
        let ty = |id: u32| P::Int(i64::from(id));
        match self {
            Self::InSpace => named("ModulesNotLoadableInSpace", &[("device", P::Group(SHIP_MAINTENANCE_ARRAY_GROUP))]),
            Self::SubsystemInSpace => named("CantFitSubSystemInSpace", &[]),
            Self::Capsule => named("CantFitToCapsule", &[]),
            Self::NotHardware { type_id } => named("ItemNotHardware", &[("itemname", ty(type_id))]),
            Self::WrongRack => named("InvalidItemForSlot", &[]),
            Self::SlotNotPresent { ship_type } => named("SlotNotPresent", &[("ship", ty(ship_type))]),
            Self::SlotOccupied => named("SlotAlreadyOccupied", &[]),
            Self::Skills { type_id, skills, count } => Ok(UserError::new(
                UserErrorCode::Named("FittingHasSkillPrerequisites"),
                UserErrorArgs::SkillPrerequisites { item: type_id, skills, count },
            )?),
            Self::NotThatShip { type_id, ship_type } => {
                named("CantFitModuleToThatShip", &[("item", P::Type(type_id)), ("ship", P::Type(ship_type))])
            }
            Self::TooManyByGroup { ship_type, type_id, group, limit, fitted } => named(
                "CantFitTooManyByGroup",
                &[
                    ("ship", ty(ship_type)),
                    ("module", ty(type_id)),
                    ("groupName", P::Group(group)),
                    ("noOfModules", P::Int(limit)),
                    ("noOfModulesFitted", P::Int(fitted)),
                ],
            ),
            Self::NoTurretSlots { type_id } => named("NotEnoughTurretSlots", &[("moduleName", P::Type(type_id))]),
            Self::NoLauncherSlots { type_id } => named("NotEnoughLauncherSlots", &[("moduleName", P::Type(type_id))]),
            Self::NoUpgradeSlots { type_id } => named("NotEnoughUpgradeSlots", &[("moduleType", ty(type_id))]),
            Self::RigSize { type_id, ship_size, rig_size } => named(
                "CannotFitRigWrongSize",
                &[("item", P::Type(type_id)), ("shipRigSize", P::Int(ship_size)), ("rigSize", P::Int(rig_size))],
            ),
            Self::Calibration { type_id } => named("NotEnoughUpgradeCapacity", &[("moduleName", P::Type(type_id))]),
            Self::SubsystemSlot { type_id } => {
                named("NoSuitableSlotsForThisSubSystem", &[("subSystemName", P::Type(type_id))])
            }
            Self::SubsystemShip { type_id, valid_ship, ship_type } => named(
                "CannotFitSubSystemNotShip",
                &[("subSystemName", P::Type(type_id)), ("validShipName", P::Type(valid_ship)), ("shipName", P::Type(ship_type))],
            ),
            // The client's own form (00260:305).
            Self::FitFailed { group } => named("ModuleFitFailed", &[("moduleName", P::Group(group)), ("reason", P::Text(""))]),
            Self::RigManual => named("CannotRemoveUpgradeManually", &[]),
            Self::Charged => named("CannotRemoveModuleWithLoadedCharges", &[]),
            Self::CantUnfitSubsystem => named("CantUnfitSubSystems", &[]),
            Self::NoFreeSlots => named("NoFreeShipSlots", &[]),
            Self::ItemChanged => Ok(UserError::new(UserErrorCode::MoveItemChanged, UserErrorArgs::None)?),
            Self::ChargeRequiresLauncher => named("ChargeRequiresLauncher", &[]),
            Self::IncompatibleCharge { charge_group, module_type, group1 } => named(
                "IncompatibleChargeGroup1",
                &[("ammoGroup", P::Group(charge_group)), ("moduleName", ty(module_type)), ("group1", P::Group(group1))],
            ),
            Self::BadAmmoSize { charge_group, size_got, module_group, size_want } => named(
                "BadAmmoSize",
                &[
                    ("ammoGroupName", P::Group(charge_group)),
                    ("sizeGot", P::Int(size_got)),
                    ("weaponGroupName", P::Group(module_group)),
                    ("sizeWant", P::Int(size_want)),
                ],
            ),
            Self::ChargesBetweenModules => named("CantMoveChargesBetweenModules", &[]),
            Self::ChargeSpace { capacity, volume } => {
                named("NotEnoughChargeSpace", &[("capacity", P::float(capacity)), ("volume", P::float(volume))])
            }
            Self::LoadingAlready { charge_type } => named("LoadingChargeSlotAlready", &[("chargeType", ty(charge_type))]),
            Self::NotEnoughCharges => named("CannotLoadNotEnoughCharges", &[]),
            Self::NoCapacityInGroup => named("NoCapacityInWeaponGroup", &[]),
        }
    }
}

/// What the rules read besides the world: the catalogs and the pilot's skills.
pub(crate) struct FitContext<'a> {
    pub catalogs: &'a CatalogBundle,
    pub requirements: &'a crate::type_requirements::TypeRequirements,
    pub snapshot: &'a DockedDogmaSnapshot,
}
pub(crate) type Checked = std::result::Result<(), FitRefusal>;

impl FitContext<'_> {
    fn ship(&self) -> u64 {
        self.snapshot.profile.ship_item_id
    }
    fn ship_type(&self) -> Result<u32> {
        Ok(u32::try_from(self.snapshot.ship.item.type_id)?)
    }
    fn type_value(&self, type_id: u32, attribute: u32) -> Result<Option<f64>> {
        self.catalogs.dogma.type_override(type_id, attribute)
    }
    /// R8 (and the online and charge skill checks): the type's direct required
    /// skills the pilot lacks, as `CheckSkillRequirementsForType` lists them
    /// (00612:272-292).
    pub(crate) fn missing_skills(&self, type_id: u32) -> Result<Option<([u32; 3], u8)>> {
        let missing: Vec<u32> = self
            .requirements
            .direct(type_id)?
            .into_iter()
            .filter(|(skill, level)| {
                !self.snapshot.skills.skills.iter().any(|known| known.type_id == *skill && known.level >= *level)
            })
            .map(|(skill, _)| skill)
            .collect();
        if missing.is_empty() {
            return Ok(None);
        }
        let mut skills = [0; 3];
        let count = missing.len().min(skills.len());
        skills[..count].copy_from_slice(&missing[..count]);
        Ok(Some((skills, count as u8)))
    }
    /// Every rule of fitting one item of `type_id` into `flag`, against the world
    /// as it stands (earlier items of the same call already fitted in it).
    /// `occupied(flag)` says whether a flag holds a module; `group_fitted` counts
    /// fitted modules of a group.
    pub(crate) fn check_fit(
        &self,
        world: &DogmaWorld,
        type_id: u32,
        flag: u32,
        occupied: impl Fn(u32) -> bool,
        group_fitted: impl Fn(u32) -> i64,
    ) -> Result<Checked> {
        let facts = self.catalogs.types.classify(u64::from(type_id))?;
        let ship = self.ship();
        let ship_type = self.ship_type()?;
        let ship_group = self.catalogs.types.classify(u64::from(ship_type))?.group_id;
        // R2
        if !self.snapshot.profile.is_docked() {
            return Ok(Err(if facts.category_id == crate::dogma_service::CATEGORY_SUBSYSTEM {
                FitRefusal::SubsystemInSpace
            } else {
                FitRefusal::InSpace
            }));
        }
        // R3
        if ship_group == GROUP_CAPSULE {
            return Ok(Err(FitRefusal::Capsule));
        }
        // R4
        let category_ok = facts.category_id == crate::dogma_service::CATEGORY_MODULE
            || facts.category_id == crate::dogma_service::CATEGORY_SUBSYSTEM;
        let Some(rack) = racks::rack_of_type(&self.catalogs.dogma, type_id)?.filter(|_| category_ok) else {
            return Ok(Err(FitRefusal::NotHardware { type_id }));
        };
        // R16: a subsystem fits its own slot of its own hull.
        if rack == Rack::Subsystem {
            let valid_ship = self.type_value(type_id, FITS_TO_SHIP_TYPE)?.unwrap_or(0.0) as u32;
            if valid_ship != ship_type {
                return Ok(Err(FitRefusal::SubsystemShip { type_id, valid_ship, ship_type }));
            }
            let slot = self.type_value(type_id, SUBSYSTEM_SLOT)?.unwrap_or(0.0) as u32;
            if slot != flag {
                return Ok(Err(FitRefusal::SubsystemSlot { type_id }));
            }
        }
        // R5
        if flags::rack_of(flag) != Some(rack) {
            return Ok(Err(FitRefusal::WrongRack));
        }
        // R6
        let slots = world.attribute(ship, slot_count_attribute(rack))?;
        if f64::from(rack.index(flag).unwrap_or(u32::MAX)) >= slots {
            return Ok(Err(FitRefusal::SlotNotPresent { ship_type }));
        }
        // R7
        if occupied(flag) {
            return Ok(Err(FitRefusal::SlotOccupied));
        }
        // R8
        if let Some((skills, count)) = self.missing_skills(type_id)? {
            return Ok(Err(FitRefusal::Skills { type_id, skills, count }));
        }
        // R9
        let listed = |attributes: [u32; 4], value: u32| -> Result<Option<bool>> {
            let mut any = false;
            for attribute in attributes {
                if let Some(listed) = self.type_value(type_id, attribute)?.filter(|v| *v > 0.0) {
                    any = true;
                    if listed as u32 == value {
                        return Ok(Some(true));
                    }
                }
            }
            Ok(any.then_some(false))
        };
        let by_group = listed(CAN_FIT_SHIP_GROUPS, ship_group)?;
        let by_type = listed(CAN_FIT_SHIP_TYPES, ship_type)?;
        if (by_group.is_some() || by_type.is_some()) && by_group != Some(true) && by_type != Some(true) {
            return Ok(Err(FitRefusal::NotThatShip { type_id, ship_type }));
        }
        // R10
        if let Some(limit) = self.type_value(type_id, MAX_GROUP_FITTED)?.filter(|v| *v > 0.0) {
            let fitted = group_fitted(facts.group_id);
            if fitted >= limit as i64 {
                return Ok(Err(FitRefusal::TooManyByGroup {
                    ship_type,
                    type_id,
                    group: facts.group_id,
                    limit: limit as i64,
                    fitted,
                }));
            }
        }
        // R11, R12 (expressions 379, 373).
        if racks::has_effect(&self.catalogs.dogma, type_id, racks::EFFECT_TURRET_FITTED)?
            && world.attribute(ship, TURRET_SLOTS_LEFT)? <= 0.0
        {
            return Ok(Err(FitRefusal::NoTurretSlots { type_id }));
        }
        if racks::has_effect(&self.catalogs.dogma, type_id, racks::EFFECT_LAUNCHER_FITTED)?
            && world.attribute(ship, LAUNCHER_SLOTS_LEFT)? <= 0.0
        {
            return Ok(Err(FitRefusal::NoLauncherSlots { type_id }));
        }
        if rack == Rack::Rig {
            // R13
            if world.attribute(ship, UPGRADE_SLOTS_LEFT)? <= 0.0 {
                return Ok(Err(FitRefusal::NoUpgradeSlots { type_id }));
            }
            // R14
            let rig_size = self.type_value(type_id, RIG_SIZE)?.unwrap_or(0.0) as i64;
            let ship_size = world.attribute(ship, RIG_SIZE)? as i64;
            if rig_size != ship_size {
                return Ok(Err(FitRefusal::RigSize { type_id, ship_size, rig_size }));
            }
            // R15 (00649:47)
            let cost = self.type_value(type_id, UPGRADE_COST)?.unwrap_or(0.0);
            if world.attribute(ship, UPGRADE_LOAD)? + cost > world.attribute(ship, UPGRADE_CAPACITY)? {
                return Ok(Err(FitRefusal::Calibration { type_id }));
            }
        }
        // R17: a type whose effects cannot start is never fitted without them.
        if self.catalogs.compile_type(type_id).is_err() {
            return Ok(Err(FitRefusal::FitFailed { group: facts.group_id }));
        }
        Ok(Ok(()))
    }
}
