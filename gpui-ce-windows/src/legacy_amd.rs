//! Hydra patch: AMD GPUs that only AMD's legacy Windows drivers support (TeraScale 2 and 3,
//! GCN 1, 2 and 3; AMD's last driver for GCN 1-3 is Adrenalin 22.6.1, from 2022). Hydra Neo
//! users on these drivers (Radeon R5 430, R7 200 series, Kaveri APUs) saw text and pictures
//! drawn wrong, with holes through which the desktop showed; the same frames drawn on WARP were
//! right (hydralauncher/hydra#3273). The device ids come from the Linux kernel's tables
//! (`include/drm/drm_pciids.h` for radeon, `drivers/gpu/drm/amd/amdgpu/amdgpu_drv.c`), every
//! id of these chip families: CEDAR, REDWOOD, JUNIPER, CYPRESS, HEMLOCK, PALM, SUMO, SUMO2,
//! BARTS, TURKS, CAICOS, CAYMAN, ARUBA (TeraScale); TAHITI, PITCAIRN, VERDE, OLAND, HAINAN
//! (GCN 1); BONAIRE, HAWAII, KAVERI, KABINI, MULLINS (GCN 2); TOPAZ, TONGA, FIJI, CARRIZO,
//! STONEY (GCN 3). Polaris and later are not listed: they have a current driver.

const AMD: u32 = 0x1002;

/// Whether the adapter with these ids is an AMD GPU on AMD's legacy driver.
pub(crate) fn is_legacy_amd(vendor_id: u32, device_id: u32) -> bool {
    vendor_id == AMD
        && u16::try_from(device_id).is_ok_and(|id| LEGACY_DEVICE_IDS.binary_search(&id).is_ok())
}

/// Sorted, for the binary search.
const LEGACY_DEVICE_IDS: &[u16] = &[
    0x1304, // KAVERI
    0x1305, // KAVERI
    0x1306, // KAVERI
    0x1307, // KAVERI
    0x1309, // KAVERI
    0x130A, // KAVERI
    0x130B, // KAVERI
    0x130C, // KAVERI
    0x130D, // KAVERI
    0x130E, // KAVERI
    0x130F, // KAVERI
    0x1310, // KAVERI
    0x1311, // KAVERI
    0x1312, // KAVERI
    0x1313, // KAVERI
    0x1315, // KAVERI
    0x1316, // KAVERI
    0x1317, // KAVERI
    0x1318, // KAVERI
    0x131B, // KAVERI
    0x131C, // KAVERI
    0x131D, // KAVERI
    0x6600, // OLAND
    0x6601, // OLAND
    0x6602, // OLAND
    0x6603, // OLAND
    0x6604, // OLAND
    0x6605, // OLAND
    0x6606, // OLAND
    0x6607, // OLAND
    0x6608, // OLAND
    0x6610, // OLAND
    0x6611, // OLAND
    0x6613, // OLAND
    0x6617, // OLAND
    0x6620, // OLAND
    0x6621, // OLAND
    0x6623, // OLAND
    0x6631, // OLAND
    0x6640, // BONAIRE
    0x6641, // BONAIRE
    0x6646, // BONAIRE
    0x6647, // BONAIRE
    0x6649, // BONAIRE
    0x664D, // BONAIRE
    0x6650, // BONAIRE
    0x6651, // BONAIRE
    0x6658, // BONAIRE
    0x665C, // BONAIRE
    0x665D, // BONAIRE
    0x665F, // BONAIRE
    0x6660, // HAINAN
    0x6663, // HAINAN
    0x6664, // HAINAN
    0x6665, // HAINAN
    0x6667, // HAINAN
    0x666F, // HAINAN
    0x6700, // CAYMAN
    0x6701, // CAYMAN
    0x6702, // CAYMAN
    0x6703, // CAYMAN
    0x6704, // CAYMAN
    0x6705, // CAYMAN
    0x6706, // CAYMAN
    0x6707, // CAYMAN
    0x6708, // CAYMAN
    0x6709, // CAYMAN
    0x6718, // CAYMAN
    0x6719, // CAYMAN
    0x671C, // CAYMAN
    0x671D, // CAYMAN
    0x671F, // CAYMAN
    0x6720, // BARTS
    0x6721, // BARTS
    0x6722, // BARTS
    0x6723, // BARTS
    0x6724, // BARTS
    0x6725, // BARTS
    0x6726, // BARTS
    0x6727, // BARTS
    0x6728, // BARTS
    0x6729, // BARTS
    0x6738, // BARTS
    0x6739, // BARTS
    0x673E, // BARTS
    0x6740, // TURKS
    0x6741, // TURKS
    0x6742, // TURKS
    0x6743, // TURKS
    0x6744, // TURKS
    0x6745, // TURKS
    0x6746, // TURKS
    0x6747, // TURKS
    0x6748, // TURKS
    0x6749, // TURKS
    0x674A, // TURKS
    0x6750, // TURKS
    0x6751, // TURKS
    0x6758, // TURKS
    0x6759, // TURKS
    0x675B, // TURKS
    0x675D, // TURKS
    0x675F, // TURKS
    0x6760, // CAICOS
    0x6761, // CAICOS
    0x6762, // CAICOS
    0x6763, // CAICOS
    0x6764, // CAICOS
    0x6765, // CAICOS
    0x6766, // CAICOS
    0x6767, // CAICOS
    0x6768, // CAICOS
    0x6770, // CAICOS
    0x6771, // CAICOS
    0x6772, // CAICOS
    0x6778, // CAICOS
    0x6779, // CAICOS
    0x677B, // CAICOS
    0x6780, // TAHITI
    0x6784, // TAHITI
    0x6788, // TAHITI
    0x678A, // TAHITI
    0x6790, // TAHITI
    0x6791, // TAHITI
    0x6792, // TAHITI
    0x6798, // TAHITI
    0x6799, // TAHITI
    0x679A, // TAHITI
    0x679B, // TAHITI
    0x679E, // TAHITI
    0x679F, // TAHITI
    0x67A0, // HAWAII
    0x67A1, // HAWAII
    0x67A2, // HAWAII
    0x67A8, // HAWAII
    0x67A9, // HAWAII
    0x67AA, // HAWAII
    0x67B0, // HAWAII
    0x67B1, // HAWAII
    0x67B8, // HAWAII
    0x67B9, // HAWAII
    0x67BA, // HAWAII
    0x67BE, // HAWAII
    0x6800, // PITCAIRN
    0x6801, // PITCAIRN
    0x6802, // PITCAIRN
    0x6806, // PITCAIRN
    0x6808, // PITCAIRN
    0x6809, // PITCAIRN
    0x6810, // PITCAIRN
    0x6811, // PITCAIRN
    0x6816, // PITCAIRN
    0x6817, // PITCAIRN
    0x6818, // PITCAIRN
    0x6819, // PITCAIRN
    0x6820, // VERDE
    0x6821, // VERDE
    0x6822, // VERDE
    0x6823, // VERDE
    0x6824, // VERDE
    0x6825, // VERDE
    0x6826, // VERDE
    0x6827, // VERDE
    0x6828, // VERDE
    0x6829, // VERDE
    0x682A, // VERDE
    0x682B, // VERDE
    0x682C, // VERDE
    0x682D, // VERDE
    0x682F, // VERDE
    0x6830, // VERDE
    0x6831, // VERDE
    0x6835, // VERDE
    0x6837, // VERDE
    0x6838, // VERDE
    0x6839, // VERDE
    0x683B, // VERDE
    0x683D, // VERDE
    0x683F, // VERDE
    0x6840, // TURKS
    0x6841, // TURKS
    0x6842, // TURKS
    0x6843, // TURKS
    0x6849, // TURKS
    0x684C, // PITCAIRN
    0x6850, // TURKS
    0x6858, // TURKS
    0x6859, // TURKS
    0x6880, // CYPRESS
    0x6888, // CYPRESS
    0x6889, // CYPRESS
    0x688A, // CYPRESS
    0x688C, // CYPRESS
    0x688D, // CYPRESS
    0x6898, // CYPRESS
    0x6899, // CYPRESS
    0x689B, // CYPRESS
    0x689C, // HEMLOCK
    0x689D, // HEMLOCK
    0x689E, // CYPRESS
    0x68A0, // JUNIPER
    0x68A1, // JUNIPER
    0x68A8, // JUNIPER
    0x68A9, // JUNIPER
    0x68B0, // JUNIPER
    0x68B8, // JUNIPER
    0x68B9, // JUNIPER
    0x68BA, // JUNIPER
    0x68BE, // JUNIPER
    0x68BF, // JUNIPER
    0x68C0, // REDWOOD
    0x68C1, // REDWOOD
    0x68C7, // REDWOOD
    0x68C8, // REDWOOD
    0x68C9, // REDWOOD
    0x68D8, // REDWOOD
    0x68D9, // REDWOOD
    0x68DA, // REDWOOD
    0x68DE, // REDWOOD
    0x68E0, // CEDAR
    0x68E1, // CEDAR
    0x68E4, // CEDAR
    0x68E5, // CEDAR
    0x68E8, // CEDAR
    0x68E9, // CEDAR
    0x68F1, // CEDAR
    0x68F2, // CEDAR
    0x68F8, // CEDAR
    0x68F9, // CEDAR
    0x68FA, // CEDAR
    0x68FE, // CEDAR
    0x6900, // TOPAZ
    0x6901, // TOPAZ
    0x6902, // TOPAZ
    0x6903, // TOPAZ
    0x6907, // TOPAZ
    0x6920, // TONGA
    0x6921, // TONGA
    0x6928, // TONGA
    0x6929, // TONGA
    0x692B, // TONGA
    0x692F, // TONGA
    0x6930, // TONGA
    0x6938, // TONGA
    0x6939, // TONGA
    0x693B, // TONGA
    0x7300, // FIJI
    0x730F, // FIJI
    0x9640, // SUMO
    0x9641, // SUMO
    0x9642, // SUMO2
    0x9643, // SUMO2
    0x9644, // SUMO2
    0x9645, // SUMO2
    0x9647, // SUMO
    0x9648, // SUMO
    0x9649, // SUMO2
    0x964A, // SUMO
    0x964B, // SUMO
    0x964C, // SUMO
    0x964E, // SUMO
    0x964F, // SUMO
    0x9802, // PALM
    0x9803, // PALM
    0x9804, // PALM
    0x9805, // PALM
    0x9806, // PALM
    0x9807, // PALM
    0x9808, // PALM
    0x9809, // PALM
    0x980A, // PALM
    0x9830, // KABINI
    0x9831, // KABINI
    0x9832, // KABINI
    0x9833, // KABINI
    0x9834, // KABINI
    0x9835, // KABINI
    0x9836, // KABINI
    0x9837, // KABINI
    0x9838, // KABINI
    0x9839, // KABINI
    0x983A, // KABINI
    0x983B, // KABINI
    0x983C, // KABINI
    0x983D, // KABINI
    0x983E, // KABINI
    0x983F, // KABINI
    0x9850, // MULLINS
    0x9851, // MULLINS
    0x9852, // MULLINS
    0x9853, // MULLINS
    0x9854, // MULLINS
    0x9855, // MULLINS
    0x9856, // MULLINS
    0x9857, // MULLINS
    0x9858, // MULLINS
    0x9859, // MULLINS
    0x985A, // MULLINS
    0x985B, // MULLINS
    0x985C, // MULLINS
    0x985D, // MULLINS
    0x985E, // MULLINS
    0x985F, // MULLINS
    0x9870, // CARRIZO
    0x9874, // CARRIZO
    0x9875, // CARRIZO
    0x9876, // CARRIZO
    0x9877, // CARRIZO
    0x98E4, // STONEY
    0x9900, // ARUBA
    0x9901, // ARUBA
    0x9903, // ARUBA
    0x9904, // ARUBA
    0x9905, // ARUBA
    0x9906, // ARUBA
    0x9907, // ARUBA
    0x9908, // ARUBA
    0x9909, // ARUBA
    0x990A, // ARUBA
    0x990B, // ARUBA
    0x990C, // ARUBA
    0x990D, // ARUBA
    0x990E, // ARUBA
    0x990F, // ARUBA
    0x9910, // ARUBA
    0x9913, // ARUBA
    0x9917, // ARUBA
    0x9918, // ARUBA
    0x9919, // ARUBA
    0x9990, // ARUBA
    0x9991, // ARUBA
    0x9992, // ARUBA
    0x9993, // ARUBA
    0x9994, // ARUBA
    0x9995, // ARUBA
    0x9996, // ARUBA
    0x9997, // ARUBA
    0x9998, // ARUBA
    0x9999, // ARUBA
    0x999A, // ARUBA
    0x999B, // ARUBA
    0x999C, // ARUBA
    0x999D, // ARUBA
    0x99A0, // ARUBA
    0x99A2, // ARUBA
    0x99A4, // ARUBA
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_sorted_and_unique() {
        assert!(LEGACY_DEVICE_IDS.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn legacy_gpus_are_recognized() {
        // Radeon R5 430 / R7 240 (Oland), R7 260X (Bonaire), A8-7600's R7 (Kaveri),
        // HD 6770 (Barts), A9-9420's R5 (Stoney)
        for id in [0x6611, 0x6613, 0x6658, 0x1313, 0x6738, 0x98E4] {
            assert!(is_legacy_amd(AMD, id), "{id:#06x}");
        }
    }

    #[test]
    fn current_gpus_and_other_vendors_are_not() {
        // RX 580 (Polaris 10), RX 6600 (Navi 23), RX 7900 XTX (Navi 31)
        for id in [0x67DF, 0x73FF, 0x744C] {
            assert!(!is_legacy_amd(AMD, id), "{id:#06x}");
        }
        // the same number from NVIDIA, and an id past u16
        assert!(!is_legacy_amd(0x10DE, 0x6611));
        assert!(!is_legacy_amd(AMD, 0x1_6611));
    }
}
