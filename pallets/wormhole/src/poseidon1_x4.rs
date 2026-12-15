//! Branchless 1-way and 4-way interleaved Poseidon1 over Goldilocks (`WIDTH = 12`, `RATE = 8`).
//!
//! Bit-exact match for `qp_plonky2_core::poseidon::Poseidon` on `GoldilocksField`, optimizing:
//! - Column-wise `(u128, u32)` accumulation in `mds_partial_layer_init` (11 reductions vs. 121).
//! - Branchless Goldilocks arithmetic (no `branch_hint()` inline-asm scheduling barriers).
//! - 4-way lockstep interleaving (`permute_4`) across 4 independent FRI query rounds, hiding the
//!   22-round serial `s[0]^7` S-box dependency chain and sharing L1 constant loads across 4 lanes.
//! - Zero-allocation overwrite-mode `hash_leaf` / `two_to_one` / `hash_no_pad`.

use qp_plonky2_verifier::{
	field::{
		extension::{Extendable, FieldExtension},
		types::{Field, PrimeField64},
	},
	hash::hash_types::HashOut,
	D, F,
};

type Ext = <F as Extendable<D>>::Extension;

pub const WIDTH: usize = 12;
pub const RATE: usize = 8;
const N_PARTIAL_ROUNDS: usize = 22;

const P: u64 = 0xFFFF_FFFF_0000_0001;
const EPS: u64 = 0xFFFF_FFFF;
const MDS_00: u128 = 25; // MDS_MATRIX_CIRC[0] (17) + MDS_MATRIX_DIAG[0] (8)

#[rustfmt::skip]
const INITIAL_FULL_ROUND_CONSTANTS: [[u64; WIDTH]; 4] = [
	[
		0xb585f766f2144405, 0x7746a55f43921ad7, 0xb2fb0d31cee799b4, 0x0f6760a4803427d7,
		0xe10d666650f4e012, 0x8cae14cb07d09bf1, 0xd438539c95f63e9f, 0xef781c7ce35b4c3d,
		0xcdc4a239b0c44426, 0x277fa208bf337bff, 0xe17653a29da578a1, 0xc54302f225db2c76,
	],
	[
		0x86287821f722c881, 0x59cd1a8a41c18e55, 0xc3b919ad495dc574, 0xa484c4c5ef6a0781,
		0x308bbd23dc5416cc, 0x6e4a40c18f30c09c, 0x9a2eedb70d8f8cfa, 0xe360c6e0ae486f38,
		0xd5c7718fbfc647fb, 0xc35eae071903ff0b, 0x849c2656969c4be7, 0xc0572c8c08cbbbad,
	],
	[
		0xe9fa634a21de0082, 0xf56f6d48959a600d, 0xf7d713e806391165, 0x8297132b32825daf,
		0xad6805e0e30b2c8a, 0xac51d9f5fcf8535e, 0x502ad7dc18c2ad87, 0x57a1550c110b3041,
		0x66bbd30e6ce0e583, 0x0da2abef589d644e, 0xf061274fdb150d61, 0x28b8ec3ae9c29633,
	],
	[
		0x92a756e67e2b9413, 0x70e741ebfee96586, 0x019d5ee2af82ec1c, 0x6f6f2ed772466352,
		0x7cf416cfe7e14ca1, 0x61df517b86a46439, 0x85dc499b11d77b75, 0x4b959b48b9c10733,
		0xe8be3e5da8043e57, 0xf5c0bc1de6da8699, 0x40b12cbf09ef74bf, 0xa637093ecb2ad631,
	],
];

#[rustfmt::skip]
const TERMINAL_FULL_ROUND_CONSTANTS: [[u64; WIDTH]; 4] = [
	[
		0x475cd3205a3bdcde, 0x18a42105c31b7e88, 0x023e7414af663068, 0x15147108121967d7,
		0xe4a3dff1d7d6fef9, 0x01a8d1a588085737, 0x11b4c74eda62beef, 0xe587cc0d69a73346,
		0x1ff7327017aa2a6e, 0x594e29c42473d06b, 0xf6f31db1899b12d5, 0xc02ac5e47312d3ca,
	],
	[
		0xe70201e960cb78b8, 0x6f90ff3b6a65f108, 0x42747a7245e7fa84, 0xd1f507e43ab749b2,
		0x1c86d265f15750cd, 0x3996ce73dd832c1c, 0x8e7fba02983224bd, 0xba0dec7103255dd4,
		0x9e9cbd781628fc5b, 0xdae8645996edd6a5, 0xdebe0853b1a1d378, 0xa49229d24d014343,
	],
	[
		0x7be5b9ffda905e1c, 0xa3c95eaec244aa30, 0x0230bca8f4df0544, 0x4135c2bebfe148c6,
		0x166fc0cc438a3c72, 0x3762b59a8ae83efa, 0xe8928a4c89114750, 0x2a440b51a4945ee5,
		0x80cefd2b7d99ff83, 0xbb9879c6e61fd62a, 0x6e7c8f1a84265034, 0x164bb2de1bbeddc8,
	],
	[
		0xf3c12fe54d5c653b, 0x40b9e922ed9771e2, 0x551f5b0fbe7b1840, 0x25032aa7c4cb1811,
		0xaaed34074b164346, 0x8ffd96bbf9c9c81d, 0x70fc91eb5937085c, 0x7f795e2a5f915440,
		0x4543d9df5476d3cb, 0xf172d73e004fc90d, 0xdfd1c4febcc81238, 0xbc8dfb627fe558fc,
	],
];

#[cfg(any(all(target_arch = "aarch64", target_feature = "neon"), target_arch = "x86_64"))]
#[rustfmt::skip]
const PARTIAL_ROUND_CONSTANTS: [[u64; WIDTH]; N_PARTIAL_ROUNDS] = [
	[0x3cc3f892184df408, 0x2e479dc157bf31bb, 0x6f49de07a6234346, 0x213ce7bede378d7b,
	 0x5b0431345d4dea83, 0xa2de45780344d6a1, 0x7103aaf94a7bf308, 0x5326fc0d97279301,
	 0xa9ceb74fec024747, 0x27f8ec88bb21b1a3, 0xfceb4fda1ded0893, 0xfac6ff1346a41675],
	[0x7131aa45268d7d8c, 0x9351036095630f9f, 0xad535b24afc26bfb, 0x4627f5c6993e44be,
	 0x645cf794b8f1cc58, 0x241c70ed0af61617, 0xacb8e076647905f1, 0x3737e9db4c4f474d,
	 0xe7ea5e33e75fffb6, 0x90dee49fc9bfc23a, 0xd1b1edf76bc09c92, 0x0b65481ba645c602],
	[0x99ad1aab0814283b, 0x438a7c91d416ca4d, 0xb60de3bcc5ea751c, 0xc99cab6aef6f58bc,
	 0x69a5ed92a72ee4ff, 0x5e7b329c1ed4ad71, 0x5fc0ac0800144885, 0x32db829239774eca,
	 0x0ade699c5830f310, 0x7cc5583b10415f21, 0x85df9ed2e166d64f, 0x6604df4fee32bcb1],
	[0xeb84f608da56ef48, 0xda608834c40e603d, 0x8f97fe408061f183, 0xa93f485c96f37b89,
	 0x6704e8ee8f18d563, 0xcee3e9ac1e072119, 0x510d0e65e2b470c1, 0xf6323f486b9038f0,
	 0x0b508cdeffa5ceef, 0xf2417089e4fb3cbd, 0x60e75c2890d15730, 0xa6217d8bf660f29c],
	[0x7159cd30c3ac118e, 0x839b4e8fafead540, 0x0d3f3e5e82920adc, 0x8f7d83bddee7bba8,
	 0x780f2243ea071d06, 0xeb915845f3de1634, 0xd19e120d26b6f386, 0x016ee53a7e5fecc6,
	 0xcb5fd54e7933e477, 0xacb8417879fd449f, 0x9c22190be7f74732, 0x5d693c1ba3ba3621],
	[0xdcef0797c2b69ec7, 0x3d639263da827b13, 0xe273fd971bc8d0e7, 0x418f02702d227ed5,
	 0x8c25fda3b503038c, 0x2cbaed4daec8c07c, 0x5f58e6afcdd6ddc2, 0x284650ac5e1b0eba,
	 0x635b337ee819dab5, 0x9f9a036ed4f2d49f, 0xb93e260cae5c170e, 0xb0a7eae879ddb76d],
	[0xd0762cbc8ca6570c, 0x34c6efb812b04bf5, 0x40bf0ab5fa14c112, 0xb6b570fc7c5740d3,
	 0x5a27b9002de33454, 0xb1a5b165b6d2b2d2, 0x8722e0ace9d1be22, 0x788ee3b37e5680fb,
	 0x14a726661551e284, 0x98b7672f9ef3b419, 0xbb93ae776bb30e3a, 0x28fd3b046380f850],
	[0x30a4680593258387, 0x337dc00c61bd9ce1, 0xd5eca244c7a4ff1d, 0x7762638264d279bd,
	 0xc1e434bedeefd767, 0x0299351a53b8ec22, 0xb2d456e4ad251b80, 0x3e9ed1fda49cea0b,
	 0x2972a92ba450bed8, 0x20216dd77be493de, 0xadffe8cf28449ec6, 0x1c4dbb1c4c27d243],
	[0x15a16a8a8322d458, 0x388a128b7fd9a609, 0x2300e5d6baedf0fb, 0x2f63aa8647e15104,
	 0xf1c36ce86ecec269, 0x27181125183970c9, 0xe584029370dca96d, 0x4d9bbc3e02f1cfb2,
	 0xea35bc29692af6f8, 0x18e21b4beabb4137, 0x1e3b9fc625b554f4, 0x25d64362697828fd],
	[0x5a3f1bb1c53a9645, 0xdb7f023869fb8d38, 0xb462065911d4e1fc, 0x49c24ae4437d8030,
	 0xd793862c112b0566, 0xaadd1106730d8feb, 0xc43b6e0e97b0d568, 0xe29024c18ee6fca2,
	 0x5e50c27535b88c66, 0x10383f20a4ff9a87, 0x38e8ee9d71a45af8, 0xdd5118375bf1a9b9],
	[0x775005982d74d7f7, 0x86ab99b4dde6c8b0, 0xb1204f603f51c080, 0xef61ac8470250ecf,
	 0x1bbcd90f132c603f, 0x0cd1dabd964db557, 0x11a3ae5beb9d1ec9, 0xf755bfeea585d11d,
	 0xa3b83250268ea4d7, 0x516306f4927c93af, 0xddb4ac49c9efa1da, 0x64bb6dec369d4418],
	[0xf9cc95c22b4c1fcc, 0x08d37f755f4ae9f6, 0xeec49b613478675b, 0xf143933aed25e0b0,
	 0xe4c5dd8255dfc622, 0xe7ad7756f193198e, 0x92c2318b87fff9cb, 0x739c25f8fd73596d,
	 0x5636cac9f16dfed0, 0xdd8f909a938e0172, 0xc6401fe115063f5b, 0x8ad97b33f1ac1455],
	[0x0c49366bb25e8513, 0x0784d3d2f1698309, 0x530fb67ea1809a81, 0x410492299bb01f49,
	 0x139542347424b9ac, 0x9cb0bd5ea1a1115e, 0x02e3f615c38f49a1, 0x985d4f4a9c5291ef,
	 0x775b9feafdcd26e7, 0x304265a6384f0f2d, 0x593664c39773012c, 0x4f0a2e5fb028f2ce],
	[0xdd611f1000c17442, 0xd8185f9adfea4fd0, 0xef87139ca9a3ab1e, 0x3ba71336c34ee133,
	 0x7d3a455d56b70238, 0x660d32e130182684, 0x297a863f48cd1f43, 0x90e0a736a751ebb7,
	 0x549f80ce550c4fd3, 0x0f73b2922f38bd64, 0x16bf1f73fb7a9c3f, 0x6d1f5a59005bec17],
	[0x02ff876fa5ef97c4, 0xc5cb72a2a51159b0, 0x8470f39d2d5c900e, 0x25abb3f1d39fcb76,
	 0x23eb8cc9b372442f, 0xd687ba55c64f6364, 0xda8d9e90fd8ff158, 0xe3cbdc7d2fe45ea7,
	 0xb9a8c9b3aee52297, 0xc0d28a5c10960bd3, 0x45d7ac9b68f71a34, 0xeeb76e397069e804],
	[0x3d06c8bd1514e2d9, 0x9c9c98207cb10767, 0x65700b51aedfb5ef, 0x911f451539869408,
	 0x7ae6849fbc3a0ec6, 0x3bb340eba06afe7e, 0xb46e9d8b682ea65e, 0x8dcf22f9a3b34356,
	 0x77bdaeda586257a7, 0xf19e400a5104d20d, 0xc368a348e46d950f, 0x9ef1cd60e679f284],
	[0xe89cd854d5d01d33, 0x5cd377dc8bb882a2, 0xa7b0fb7883eee860, 0x7684403ec392950d,
	 0x5fa3f06f4fed3b52, 0x8df57ac11bc04831, 0x2db01efa1e1e1897, 0x54846de4aadb9ca2,
	 0xba6745385893c784, 0x541d496344d2c75b, 0xe909678474e687fe, 0xdfe89923f6c9c2ff],
	[0xece5a71e0cfedc75, 0x5ff98fd5d51fe610, 0x83e8941918964615, 0x5922040b47f150c1,
	 0xf97d750e3dd94521, 0x5080d4c2b86f56d7, 0xa7de115b56c78d70, 0x6a9242ac87538194,
	 0xf7856ef7f9173e44, 0x2265fc92feb0dc09, 0x17dfc8e4f7ba8a57, 0x9001a64209f21db8],
	[0x90004c1371b893c5, 0xb932b7cf752e5545, 0xa0b1df81b6fe59fc, 0x8ef1dd26770af2c2,
	 0x0541a4f9cfbeed35, 0x9e61106178bfc530, 0xb3767e80935d8af2, 0x0098d5782065af06,
	 0x31d191cd5c1466c7, 0x410fefafa319ac9d, 0xbdf8f242e316c4ab, 0x9e8cd55b57637ed0],
	[0xde122bebe9a39368, 0x4d001fd58f002526, 0xca6637000eb4a9f8, 0x2f2339d624f91f78,
	 0x6d1a7918c80df518, 0xdf9a4939342308e9, 0xebc2151ee6c8398c, 0x03cc2ba8a1116515,
	 0xd341d037e840cf83, 0x387cb5d25af4afcc, 0xbba2515f22909e87, 0x7248fe7705f38e47],
	[0x4d61e56a525d225a, 0x262e963c8da05d3d, 0x59e89b094d220ec2, 0x055d5b52b78b9c5e,
	 0x82b27eb33514ef99, 0xd30094ca96b7ce7b, 0xcf5cb381cd0a1535, 0xfeed4db6919e5a7c,
	 0x41703f53753be59f, 0x5eeea940fcde8b6f, 0x4cd1f1b175100206, 0x4a20358574454ec0],
	[0x1478d361dbbf9fac, 0x6f02dc07d141875c, 0x296a202ed8e556a2, 0x2afd67999bf32ee5,
	 0x7acfd96efa95491d, 0x6798ba0c0abb2c6d, 0x34c6f57b26c92122, 0x5736e1bad206b5de,
	 0x20057d2a0056521b, 0x3dea5bd5d0578bd7, 0x16e50d897d4634ac, 0x29bff3ecb9b7a6e3],
];

#[rustfmt::skip]
const FAST_PARTIAL_FIRST_ROUND_CONSTANT: [u64; WIDTH] = [
	0x3cc3f892184df408, 0xe993fd841e7e97f1, 0xf2831d3575f0f3af, 0xd2500e0a350994ca,
	0xc5571f35d7288633, 0x91d89c5184109a02, 0xf37f925d04e5667b, 0x2d6e448371955a69,
	0x740ef19ce01398a1, 0x694d24c0752fdf45, 0x60936af96ee2f148, 0xc33448feadc78f0c,
];

#[rustfmt::skip]
const FAST_PARTIAL_ROUND_CONSTANTS: [u64; N_PARTIAL_ROUNDS] = [
	0x74cb2e819ae421ab, 0xd2559d2370e7f663, 0x62bf78acf843d17c, 0xd5ab7b67e14d1fb4,
	0xb9fe2ae6e0969bdc, 0xe33fdf79f92a10e8, 0x0ea2bb4c2b25989b, 0xca9121fbf9d38f06,
	0xbdd9b0aa81f58fa4, 0x83079fa4ecf20d7e, 0x650b838edfcc4ad3, 0x77180c88583c76ac,
	0xaf8c20753143a180, 0xb8ccfe9989a39175, 0x954a1729f60cc9c5, 0xdeb5b550c4dca53b,
	0xf01bb0b00f77011e, 0xa1ebb404b676afd9, 0x860b6e1597a0173e, 0x308bb65a036acbce,
	0x1aca78f31c97c876, 0x0,
];

#[rustfmt::skip]
const FAST_PARTIAL_ROUND_VS: [[u64; 11]; N_PARTIAL_ROUNDS] = [
	[0x94877900674181c3, 0xc6c67cc37a2a2bbd, 0xd667c2055387940f, 0x0ba63a63e94b5ff0,
	 0x99460cc41b8f079f, 0x7ff02375ed524bb3, 0xea0870b47a8caf0e, 0xabcad82633b7bc9d,
	 0x3b8d135261052241, 0xfb4515f5e5b0d539, 0x3ee8011c2b37f77c],
	[0x0adef3740e71c726, 0xa37bf67c6f986559, 0xc6b16f7ed4fa1b00, 0x6a065da88d8bfc3c,
	 0x4cabc0916844b46f, 0x407faac0f02e78d1, 0x07a786d9cf0852cf, 0x42433fb6949a629a,
	 0x891682a147ce43b0, 0x26cfd58e7b003b55, 0x2bbf0ed7b657acb3],
	[0x481ac7746b159c67, 0xe367de32f108e278, 0x73f260087ad28bec, 0x5cfc82216bc1bdca,
	 0xcaccc870a2663a0e, 0xdb69cd7b4298c45d, 0x7bc9e0c57243e62d, 0x3cc51c5d368693ae,
	 0x366b4e8cc068895b, 0x2bd18715cdabbca4, 0xa752061c4f33b8cf],
	[0xb22d2432b72d5098, 0x9e18a487f44d2fe4, 0x4b39e14ce22abd3c, 0x9e77fde2eb315e0d,
	 0xca5e0385fe67014d, 0x0c2cb99bf1b6bddb, 0x99ec1cd2a4460bfe, 0x8577a815a2ff843f,
	 0x7d80a6b4fd6518a5, 0xeb6c67123eab62cb, 0x8f7851650eca21a5],
	[0x11ba9a1b81718c2a, 0x9f7d798a3323410c, 0xa821855c8c1cf5e5, 0x535e8d6fac0031b2,
	 0x404e7c751b634320, 0xa729353f6e55d354, 0x4db97d92e58bb831, 0xb53926c27897bf7d,
	 0x965040d52fe115c5, 0x9565fa41ebd31fd7, 0xaae4438c877ea8f4],
	[0x37f4e36af6073c6e, 0x4edc0918210800e9, 0xc44998e99eae4188, 0x9f4310d05d068338,
	 0x9ec7fe4350680f29, 0xc5b2c1fdc0b50874, 0xa01920c5ef8b2ebe, 0x59fa6f8bd91d58ba,
	 0x8bfc9eb89b515a82, 0xbe86a7a2555ae775, 0xcbb8bbaa3810babf],
	[0x577f9a9e7ee3f9c2, 0x88c522b949ace7b1, 0x82f07007c8b72106, 0x8283d37c6675b50e,
	 0x98b074d9bbac1123, 0x75c56fb7758317c1, 0xfed24e206052bc72, 0x26d7c3d1bc07dae5,
	 0xf88c5e441e28dbb4, 0x4fe27f9f96615270, 0x514d4ba49c2b14fe],
	[0xf02a3ac068ee110b, 0x0a3630dafb8ae2d7, 0xce0dc874eaf9b55c, 0x9a95f6cff5b55c7e,
	 0x626d76abfed00c7b, 0xa0c1cf1251c204ad, 0xdaebd3006321052c, 0x3d4bd48b625a8065,
	 0x7f1e584e071f6ed2, 0x720574f0501caed3, 0xe3260ba93d23540a],
	[0xab1cbd41d8c1e335, 0x9322ed4c0bc2df01, 0x51c3c0983d4284e5, 0x94178e291145c231,
	 0xfd0f1a973d6b2085, 0xd427ad96e2b39719, 0x8a52437fecaac06b, 0xdc20ee4b8c4c9a80,
	 0xa2c98e9549da2100, 0x1603fe12613db5b6, 0x0e174929433c5505],
	[0x3d4eab2b8ef5f796, 0xcfff421583896e22, 0x4143cb32d39ac3d9, 0x22365051b78a5b65,
	 0x6f7fd010d027c9b6, 0xd9dd36fba77522ab, 0xa44cf1cb33e37165, 0x3fc83d3038c86417,
	 0xc4588d418e88d270, 0xce1320f10ab80fe2, 0xdb5eadbbec18de5d],
	[0x1183dfce7c454afd, 0x21cea4aa3d3ed949, 0x0fce6f70303f2304, 0x19557d34b55551be,
	 0x4c56f689afc5bbc9, 0xa1e920844334f944, 0xbad66d423d2ec861, 0xf318c785dc9e0479,
	 0x99e2032e765ddd81, 0x400ccc9906d66f45, 0xe1197454db2e0dd9],
	[0x84d1ecc4d53d2ff1, 0xd8af8b9ceb4e11b6, 0x335856bb527b52f4, 0xc756f17fb59be595,
	 0xc0654e4ea5553a78, 0x9e9a46b61f2ea942, 0x14fc8b5b3b809127, 0xd7009f0f103be413,
	 0x3e0ee7b7a9fb4601, 0xa74e888922085ed7, 0xe80a7cde3d4ac526],
	[0x238aa6daa612186d, 0x9137a5c630bad4b4, 0xc7db3817870c5eda, 0x217e4f04e5718dc9,
	 0xcae814e2817bd99d, 0xe3292e7ab770a8ba, 0x7bb36ef70b6b9482, 0x3c7835fb85bca2d3,
	 0xfe2cdf8ee3c25e86, 0x61b3915ad7274b20, 0xeab75ca7c918e4ef],
	[0xd6e15ffc055e154e, 0xec67881f381a32bf, 0xfbb1196092bf409c, 0xdc9d2e07830ba226,
	 0x0698ef3245ff7988, 0x194fae2974f8b576, 0x7a5d9bea6ca4910e, 0x7aebfea95ccdd1c9,
	 0xf9bd38a67d5f0e86, 0xfa65539de65492d8, 0xf0dfcbe7653ff787],
	[0x0bd87ad390420258, 0x0ad8617bca9e33c8, 0x0c00ad377a1e2666, 0x0ac6fc58b3f0518f,
	 0x0c0cc8a892cc4173, 0x0c210accb117bc21, 0x0b73630dbb46ca18, 0x0c8be4920cbd4a54,
	 0x0bfe877a21be1690, 0x0ae790559b0ded81, 0x0bf50db2f8d6ce31],
	[0x000cf29427ff7c58, 0x000bd9b3cf49eec8, 0x000d1dc8aa81fb26, 0x000bc792d5c394ef,
	 0x000d2ae0b2266453, 0x000d413f12c496c1, 0x000c84128cfed618, 0x000db5ebd48fc0d4,
	 0x000d1b77326dcb90, 0x000beb0ccc145421, 0x000d10e5b22b11d1],
	[0x00000e24c99adad8, 0x00000cf389ed4bc8, 0x00000e580cbf6966, 0x00000cde5fd7e04f,
	 0x00000e63628041b3, 0x00000e7e81a87361, 0x00000dabe78f6d98, 0x00000efb14cac554,
	 0x00000e5574743b10, 0x00000d05709f42c1, 0x00000e4690c96af1],
	[0x0000000f7157bc98, 0x0000000e3006d948, 0x0000000fa65811e6, 0x0000000e0d127e2f,
	 0x0000000fc18bfe53, 0x0000000fd002d901, 0x0000000eed6461d8, 0x0000001068562754,
	 0x0000000fa0236f50, 0x0000000e3af13ee1, 0x0000000fa460f6d1],
	[0x0000000011131738, 0x000000000f56d588, 0x0000000011050f86, 0x000000000f848f4f,
	 0x00000000111527d3, 0x00000000114369a1, 0x00000000106f2f38, 0x0000000011e2ca94,
	 0x00000000110a29f0, 0x000000000fa9f5c1, 0x0000000010f625d1],
	[0x000000000011f718, 0x000000000010b6c8, 0x0000000000134a96, 0x000000000010cf7f,
	 0x0000000000124d03, 0x000000000013f8a1, 0x0000000000117c58, 0x0000000000132c94,
	 0x0000000000134fc0, 0x000000000010a091, 0x0000000000128961],
	[0x0000000000001300, 0x0000000000001750, 0x000000000000114e, 0x000000000000131f,
	 0x000000000000167b, 0x0000000000001371, 0x0000000000001230, 0x000000000000182c,
	 0x0000000000001368, 0x0000000000000f31, 0x00000000000015c9],
	[0x0000000000000014, 0x0000000000000022, 0x0000000000000012, 0x0000000000000027,
	 0x000000000000000d, 0x000000000000000d, 0x000000000000001c, 0x0000000000000002,
	 0x0000000000000010, 0x0000000000000029, 0x000000000000000f],
];

#[rustfmt::skip]
const FAST_PARTIAL_ROUND_W_HATS: [[u64; 11]; N_PARTIAL_ROUNDS] = [
	[0x3d999c961b7c63b0, 0x814e82efcd172529, 0x2421e5d236704588, 0x887af7d4dd482328,
	 0xa5e9c291f6119b27, 0xbdc52b2676a4b4aa, 0x64832009d29bcf57, 0x09c4155174a552cc,
	 0x463f9ee03d290810, 0xc810936e64982542, 0x043b1c289f7bc3ac],
	[0x673655aae8be5a8b, 0xd510fe714f39fa10, 0x2c68a099b51c9e73, 0xa667bfa9aa96999d,
	 0x4d67e72f063e2108, 0xf84dde3e6acda179, 0x40f9cc8c08f80981, 0x5ead032050097142,
	 0x6591b02092d671bb, 0x00e18c71963dd1b7, 0x8a21bcd24a14218a],
	[0x202800f4addbdc87, 0xe4b5bdb1cc3504ff, 0xbe32b32a825596e7, 0x8e0f68c5dc223b9a,
	 0x58022d9e1c256ce3, 0x584d29227aa073ac, 0x8b9352ad04bef9e7, 0xaead42a3f445ecbf,
	 0x3c667a1d833a3cca, 0xda6f61838efa1ffe, 0xe8f749470bd7c446],
	[0xc5b85bab9e5b3869, 0x45245258aec51cf7, 0x16e6b8e68b931830, 0xe2ae0f051418112c,
	 0x0470e26a0093a65b, 0x6bef71973a8146ed, 0x119265be51812daf, 0xb0be7356254bea2e,
	 0x8584defff7589bd7, 0x3c5fe4aeb1fb52ba, 0x9e7cd88acf543a5e],
	[0x179be4bba87f0a8c, 0xacf63d95d8887355, 0x6696670196b0074f, 0xd99ddf1fe75085f9,
	 0xc2597881fef0283b, 0xcf48395ee6c54f14, 0x15226a8e4cd8d3b6, 0xc053297389af5d3b,
	 0x2c08893f0d1580e2, 0x0ed3cbcff6fcc5ba, 0xc82f510ecf81f6d0],
	[0x94b06183acb715cc, 0x500392ed0d431137, 0x861cc95ad5c86323, 0x05830a443f86c4ac,
	 0x3b68225874a20a7c, 0x10b3309838e236fb, 0x9b77fc8bcd559e2c, 0xbdecf5e0cb9cb213,
	 0x30276f1221ace5fa, 0x7935dd342764a144, 0xeac6db520bb03708],
	[0x7186a80551025f8f, 0x622247557e9b5371, 0xc4cbe326d1ad9742, 0x55f1523ac6a23ea2,
	 0xa13dfe77a3d52f53, 0xe30750b6301c0452, 0x08bd488070a3a32b, 0xcd800caef5b72ae3,
	 0x83329c90f04233ce, 0xb5b99e6664a0a3ee, 0x6b0731849e200a7f],
	[0xec3fabc192b01799, 0x382b38cee8ee5375, 0x3bfb6c3f0e616572, 0x514abd0cf6c7bc86,
	 0x47521b1361dcc546, 0x178093843f863d14, 0xad1003c5d28918e7, 0x738450e42495bc81,
	 0xaf947c59af5e4047, 0x4653fb0685084ef2, 0x057fde2062ae35bf],
	[0xe376678d843ce55e, 0x66f3860d7514e7fc, 0x7817f3dfff8b4ffa, 0x3929624a9def725b,
	 0x0126ca37f215a80a, 0xfce2f5d02762a303, 0x1bc927375febbad7, 0x85b481e5243f60bf,
	 0x2d3c5f42a39c91a0, 0x0811719919351ae8, 0xf669de0add993131],
	[0x7de38bae084da92d, 0x5b848442237e8a9b, 0xf6c705da84d57310, 0x31e6a4bdb6a49017,
	 0x889489706e5c5c0f, 0x0e4a205459692a1b, 0xbac3fa75ee26f299, 0x5f5894f4057d755e,
	 0xb0dc3ecd724bb076, 0x5e34d8554a6452ba, 0x04f78fd8c1fdcc5f],
	[0x4dd19c38779512ea, 0xdb79ba02704620e9, 0x92a29a3675a5d2be, 0xd5177029fe495166,
	 0xd32b3298a13330c1, 0x251c4a3eb2c5f8fd, 0xe1c48b26e0d98825, 0x3301d3362a4ffccb,
	 0x09bb6c88de8cd178, 0xdc05b676564f538a, 0x60192d883e473fee],
	[0x16b9774801ac44a0, 0x3cb8411e786d3c8e, 0xa86e9cf505072491, 0x0178928152e109ae,
	 0x5317b905a6e1ab7b, 0xda20b3be7f53d59f, 0xcb97dedecebee9ad, 0x4bd545218c59f58d,
	 0x77dc8d856c05a44a, 0x87948589e4f243fd, 0x7e5217af969952c2],
	[0xbc58987d06a84e4d, 0x0b5d420244c9cae3, 0xa3c4711b938c02c0, 0x3aace640a3e03990,
	 0x865a0f3249aacd8a, 0x8d00b2a7dbed06c7, 0x6eacb905beb7e2f8, 0x045322b216ec3ec7,
	 0xeb9de00d594828e6, 0x088c5f20df9e5c26, 0xf555f4112b19781f],
	[0xa8cedbff1813d3a7, 0x50dcaee0fd27d164, 0xf1cb02417e23bd82, 0xfaf322786e2abe8b,
	 0x937a4315beb5d9b6, 0x1b18992921a11d85, 0x7d66c4368b3c497b, 0x0e7946317a6b4e99,
	 0xbe4430134182978b, 0x3771e82493ab262d, 0xa671690d8095ce82],
	[0xb035585f6e929d9d, 0xba1579c7e219b954, 0xcb201cf846db4ba3, 0x287bf9177372cf45,
	 0xa350e4f61147d0a6, 0xd5d0ecfb50bcff99, 0x2e166aa6c776ed21, 0xe1e66c991990e282,
	 0x662b329b01e7bb38, 0x8aa674b36144d9a9, 0xcbabf78f97f95e65],
	[0xeec24b15a06b53fe, 0xc8a7aa07c5633533, 0xefe9c6fa4311ad51, 0xb9173f13977109a1,
	 0x69ce43c9cc94aedc, 0xecf623c9cd118815, 0x28625def198c33c7, 0xccfc5f7de5c3636a,
	 0xf5e6c40f1621c299, 0xcec0e58c34cb64b1, 0xa868ea113387939f],
	[0xd8dddbdc5ce4ef45, 0xacfc51de8131458c, 0x146bb3c0fe499ac0, 0x9e65309f15943903,
	 0x80d0ad980773aa70, 0xf97817d4ddbf0607, 0xe4626620a75ba276, 0x0dfdc7fd6fc74f66,
	 0xf464864ad6f2bb93, 0x02d55e52a5d44414, 0xdd8de62487c40925],
	[0xc15acf44759545a3, 0xcbfdcf39869719d4, 0x33f62042e2f80225, 0x2599c5ead81d8fa3,
	 0x0b306cb6c1d7c8d0, 0x658c80d3df3729b1, 0xe8d1b2b21b41429c, 0xa1b67f09d4b3ccb8,
	 0x0e1adf8b84437180, 0x0d593a5e584af47b, 0xa023d94c56e151c7],
	[0x49026cc3a4afc5a6, 0xe06dff00ab25b91b, 0x0ab38c561e8850ff, 0x92c3c8275e105eeb,
	 0xb65256e546889bd0, 0x3c0468236ea142f6, 0xee61766b889e18f2, 0xa206f41b12c30415,
	 0x02fe9d756c9f12d1, 0xe9633210630cbf12, 0x1ffea9fe85a0b0b1],
	[0x81d1ae8cc50240f3, 0xf4c77a079a4607d7, 0xed446b2315e3efc1, 0x0b0a6b70915178c3,
	 0xb11ff3e089f15d9a, 0x1d4dba0b7ae9cc18, 0x65d74e2f43b48d05, 0xa2df8c6b8ae0804a,
	 0xa4e6f0a8c33348a6, 0xc0a26efc7be5669b, 0xa6b6582c547d0d60],
	[0x84afc741f1c13213, 0x2f8f43734fc906f3, 0xde682d72da0a02d9, 0x0bb005236adb9ef2,
	 0x5bdf35c10a8b5624, 0x0739a8a343950010, 0x52f515f44785cfbc, 0xcbaf4e5d82856c60,
	 0xac9ea09074e3e150, 0x8f0fa011a2035fb0, 0x1a37905d8450904a],
	[0x3abeb80def61cc85, 0x9d19c9dd4eac4133, 0x075a652d9641a985, 0x9daf69ae1b67e667,
	 0x364f71da77920a18, 0x50bd769f745c95b1, 0xf223d1180dbbf3fc, 0x2f885e584e04aa99,
	 0xb69a0fa70aea684a, 0x09584acaa6e062a0, 0x0bc051640145b19b],
];

#[rustfmt::skip]
const FAST_PARTIAL_ROUND_INITIAL_MATRIX: [[u64; 11]; 11] = [
	[0x80772dc2645b280b, 0xdc927721da922cf8, 0xc1978156516879ad, 0x90e80c591f48b603,
	 0x3a2432625475e3ae, 0x00a2d4321cca94fe, 0x77736f524010c932, 0x904d3f2804a36c54,
	 0xbf9b39e28a16f354, 0x3a1ded54a6cd058b, 0x42392870da5737cf],
	[0xe796d293a47a64cb, 0xb124c33152a2421a, 0x0ee5dc0ce131268a, 0xa9032a52f930fae6,
	 0x7e33ca8c814280de, 0xad11180f69a8c29e, 0xc75ac6d5b5a10ff3, 0xf0674a8dc5a387ec,
	 0xb36d43120eaa5e2b, 0x6f232aab4b533a25, 0x3a1ded54a6cd058b],
	[0xdcedab70f40718ba, 0x14a4a64da0b2668f, 0x4715b8e5ab34653b, 0x1e8916a99c93a88e,
	 0xbba4b5d86b9a3b2c, 0xe76649f9bd5d5c2e, 0xaf8e2518a1ece54d, 0xdcda1344cdca873f,
	 0xcd080204256088e5, 0xb36d43120eaa5e2b, 0xbf9b39e28a16f354],
	[0xf4a437f2888ae909, 0xc537d44dc2875403, 0x7f68007619fd8ba9, 0xa4911db6a32612da,
	 0x2f7e9aade3fdaec1, 0xe7ffd578da4ea43d, 0x43a608e7afa6b5c2, 0xca46546aa99e1575,
	 0xdcda1344cdca873f, 0xf0674a8dc5a387ec, 0x904d3f2804a36c54],
	[0xf97abba0dffb6c50, 0x5e40f0c9bb82aab5, 0x5996a80497e24a6b, 0x07084430a7307c9a,
	 0xad2f570a5b8545aa, 0xab7f81fef4274770, 0xcb81f535cf98c9e9, 0x43a608e7afa6b5c2,
	 0xaf8e2518a1ece54d, 0xc75ac6d5b5a10ff3, 0x77736f524010c932],
	[0x7f8e41e0b0a6cdff, 0x4b1ba8d40afca97d, 0x623708f28fca70e8, 0xbf150dc4914d380f,
	 0xc26a083554767106, 0x753b8b1126665c22, 0xab7f81fef4274770, 0xe7ffd578da4ea43d,
	 0xe76649f9bd5d5c2e, 0xad11180f69a8c29e, 0x00a2d4321cca94fe],
	[0x726af914971c1374, 0x1d7f8a2cce1a9d00, 0x18737784700c75cd, 0x7fb45d605dd82838,
	 0x862361aeab0f9b6e, 0xc26a083554767106, 0xad2f570a5b8545aa, 0x2f7e9aade3fdaec1,
	 0xbba4b5d86b9a3b2c, 0x7e33ca8c814280de, 0x3a2432625475e3ae],
	[0x64dd936da878404d, 0x4db9a2ead2bd7262, 0xbe2e19f6d07f1a83, 0x02290fe23c20351a,
	 0x7fb45d605dd82838, 0xbf150dc4914d380f, 0x07084430a7307c9a, 0xa4911db6a32612da,
	 0x1e8916a99c93a88e, 0xa9032a52f930fae6, 0x90e80c591f48b603],
	[0x85418a9fef8a9890, 0xd8a2eb7ef5e707ad, 0xbfe85ababed2d882, 0xbe2e19f6d07f1a83,
	 0x18737784700c75cd, 0x623708f28fca70e8, 0x5996a80497e24a6b, 0x7f68007619fd8ba9,
	 0x4715b8e5ab34653b, 0x0ee5dc0ce131268a, 0xc1978156516879ad],
	[0x156048ee7a738154, 0x91f7562377e81df5, 0xd8a2eb7ef5e707ad, 0x4db9a2ead2bd7262,
	 0x1d7f8a2cce1a9d00, 0x4b1ba8d40afca97d, 0x5e40f0c9bb82aab5, 0xc537d44dc2875403,
	 0x14a4a64da0b2668f, 0xb124c33152a2421a, 0xdc927721da922cf8],
	[0xd841e8ef9dde8ba0, 0x156048ee7a738154, 0x85418a9fef8a9890, 0x64dd936da878404d,
	 0x726af914971c1374, 0x7f8e41e0b0a6cdff, 0xf97abba0dffb6c50, 0xf4a437f2888ae909,
	 0xdcedab70f40718ba, 0xe796d293a47a64cb, 0x80772dc2645b280b],
];

// ============================================================================
// Branchless Goldilocks arithmetic (aarch64 inline asm + portable fallback)
// ============================================================================

#[inline(always)]
pub fn gl_canonical(x: u64) -> u64 {
	let sub = x.wrapping_sub(P);
	if x >= P {
		sub
	} else {
		x
	}
}

/// Addition modulo `P` when `rhs < P` (e.g. round constants) and `lhs` is any `u64`.
/// Since `lhs + rhs < 2^64 + P`, at most one carry adjustment is ever needed.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn gl_add_canon(a: u64, b: u64) -> u64 {
	let res: u64;
	// SAFETY: Pure arithmetic registers only, no memory access or stack writes.
	unsafe {
		core::arch::asm!(
			"adds  {res}, {a}, {b}",
			"csetm {adj:w}, cs",
			"add   {res}, {res}, {adj}",
			a = in(reg) a,
			b = in(reg) b,
			res = out(reg) res,
			adj = out(reg) _,
			options(pure, nomem, nostack),
		);
	}
	res
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn gl_add_canon(a: u64, b: u64) -> u64 {
	let res: u64;
	let adj: u64;
	// SAFETY: Pure arithmetic registers only. `b < P` implies `a + b < 2^64 + P`, so at most
	// one carry adjustment (`EPS = 0xFFFF_FFFF`) is ever needed.
	unsafe {
		core::arch::asm!(
			"add {0}, {1}",
			"sbb {1:e}, {1:e}",
			inlateout(reg) a => res,
			inlateout(reg) b => adj,
			options(pure, nomem, nostack),
		);
	}
	res.wrapping_add(adj)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[inline(always)]
fn gl_add_canon(a: u64, b: u64) -> u64 {
	let (sum, c1) = a.overflowing_add(b);
	sum.wrapping_add(if c1 { EPS } else { 0 })
}

#[inline(always)]
#[allow(dead_code)]
fn gl_add(a: u64, b: u64) -> u64 {
	let (sum, c1) = a.overflowing_add(b);
	let (sum, c2) = sum.overflowing_add(if c1 { EPS } else { 0 });
	sum.wrapping_add(if c2 { EPS } else { 0 })
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn reduce96(lo: u64, hi: u32) -> u64 {
	let t1: u64;
	// SAFETY: Pure arithmetic registers only. `hi * EPS <= (2^32-1)^2 < P`, so `lo + t1 < 2^64 +
	// P`.
	unsafe {
		core::arch::asm!(
			"umull {t1}, {hi:w}, {eps:w}",
			hi = in(reg) hi as u64,
			eps = in(reg) EPS,
			t1 = lateout(reg) t1,
			options(pure, nomem, nostack, preserves_flags),
		);
	}
	gl_add_canon(lo, t1)
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn reduce96(lo: u64, hi: u32) -> u64 {
	let t1 = (hi as u64) * EPS;
	let (sum, c1) = lo.overflowing_add(t1);
	sum.wrapping_add(if c1 { EPS } else { 0 })
}

/// Branchless full `u128 -> Goldilocks u64` reduction valid for ALL `x <= u128::MAX`.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn reduce128(x: u128) -> u64 {
	let lo = x as u64;
	let hi = (x >> 64) as u64;
	let res: u64;
	// SAFETY: Pure arithmetic registers only. Verified overflow-free for every `(lo, hi)` pair.
	unsafe {
		core::arch::asm!(
			"subs  {t0}, {lo}, {hi}, lsr #32",
			"csetm {adj:w}, cc",
			"sub   {t0}, {t0}, {adj}",
			"umull {t1}, {hi:w}, {eps:w}",
			"adds  {res}, {t0}, {t1}",
			"csetm {adj:w}, cs",
			"add   {res}, {res}, {adj}",
			lo = in(reg) lo,
			hi = in(reg) hi,
			eps = in(reg) EPS,
			t0 = out(reg) _,
			t1 = out(reg) _,
			adj = out(reg) _,
			res = lateout(reg) res,
			options(pure, nomem, nostack),
		);
	}
	res
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn reduce128(x: u128) -> u64 {
	let x_lo = x as u64;
	let x_hi = (x >> 64) as u64;
	let x_hi_hi = x_hi >> 32;
	let x_hi_lo = x_hi & EPS;

	let (t0, borrow) = x_lo.overflowing_sub(x_hi_hi);
	let t0 = t0.wrapping_sub(if borrow { EPS } else { 0 });
	let t1 = x_hi_lo * EPS;
	let (res, carry) = t0.overflowing_add(t1);
	res.wrapping_add(if carry { EPS } else { 0 })
}

#[inline(always)]
fn add_u160((lo, hi): (u128, u32), y: u128) -> (u128, u32) {
	let (new_lo, over) = lo.overflowing_add(y);
	(new_lo, hi + u32::from(over))
}

#[inline(always)]
fn reduce160((lo, hi): (u128, u32)) -> u64 {
	let lo_hi = (lo >> 64) as u64;
	let lo_lo = lo as u64;
	let red_hi = reduce96(lo_hi, hi);
	reduce128(((red_hi as u128) << 64) + (lo_lo as u128))
}

#[inline(always)]
fn gl_mul(a: u64, b: u64) -> u64 {
	reduce128((a as u128) * (b as u128))
}

#[inline(always)]
fn gl_mul_add(a: u64, b: u64, c: u64) -> u64 {
	reduce128((a as u128) * (b as u128) + (c as u128))
}

#[inline(always)]
fn gl_exp7(x: u64) -> u64 {
	let x2 = gl_mul(x, x);
	let x3 = gl_mul(x2, x);
	let x4 = gl_mul(x2, x2);
	gl_mul(x3, x4)
}

/// Breadth-first full-round S-box: computes all 12 `x^2`, then all 12 `(x^3, x^4)`, then `x^7`
/// so out-of-order multiplier pipelines stay 100% saturated.
#[inline(always)]
fn sbox_layer_full_1(s: &mut [u64; WIDTH], rc: &[u64; WIDTH]) {
	let mut x = [0u64; WIDTH];
	let mut x2 = [0u64; WIDTH];
	for i in 0..WIDTH {
		let v = gl_add_canon(s[i], rc[i]);
		x[i] = v;
		x2[i] = gl_mul(v, v);
	}
	let mut x3 = [0u64; WIDTH];
	let mut x4 = [0u64; WIDTH];
	for i in 0..WIDTH {
		x3[i] = gl_mul(x[i], x2[i]);
		x4[i] = gl_mul(x2[i], x2[i]);
	}
	for i in 0..WIDTH {
		s[i] = gl_mul(x3[i], x4[i]);
	}
}

// ============================================================================
// NEON 3x4 FFT circulant MDS layer on aarch64 + portable split-32 fallback
// ============================================================================

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon_mds {
	use super::{
		gl_mul, EPS, INITIAL_FULL_ROUND_CONSTANTS, PARTIAL_ROUND_CONSTANTS,
		TERMINAL_FULL_ROUND_CONSTANTS, WIDTH,
	};
	use core::{
		arch::{aarch64::*, asm},
		mem::transmute,
	};

	#[inline(always)]
	unsafe fn add_canon_u64x2(a: uint64x2_t, b: uint64x2_t) -> uint64x2_t {
		let sum = vaddq_u64(a, b);
		let wrap = vcgtq_u64(a, sum);
		vsraq_n_u64::<32>(sum, wrap)
	}

	/// Scalar full-round S-box (`x^7`) + NEON 3x4 FFT MDS on a single state.
	#[inline(always)]
	unsafe fn full_round_fast(s: &mut [u64; WIDTH], rc: &[u64; WIDTH], consts: uint32x4_t) {
		super::sbox_layer_full_1(s, rc);
		let mut v = load_state(s);
		mds_layer_vec(&mut v, consts);
		store_state(&v, s);
	}

	/// 2-way permutation: scalar full S-box + NEON MDS + 2-way NEON partial rounds.
	#[inline(always)]
	pub fn permute_2_fast(states: &mut [[u64; WIDTH]; 2]) {
		// SAFETY: `target_feature = "neon"` guaranteed by cfg.
		unsafe {
			let consts = load_consts();
			for rc in &INITIAL_FULL_ROUND_CONSTANTS {
				full_round_fast(&mut states[0], rc, consts);
				full_round_fast(&mut states[1], rc, consts);
			}

			let mut v0 = load_state(&states[0]);
			let mut v1 = load_state(&states[1]);
			for rc in &PARTIAL_ROUND_CONSTANTS {
				let rcp = rc.as_ptr();
				for i in 0..6 {
					let c = vld1q_u64(rcp.add(2 * i));
					v0[i] = add_canon_u64x2(v0[i], c);
					v1[i] = add_canon_u64x2(v1[i], c);
				}
				let a0 = vgetq_lane_u64::<0>(v0[0]);
				let a1 = vgetq_lane_u64::<0>(v1[0]);
				let a0_2 = gl_mul(a0, a0);
				let a1_2 = gl_mul(a1, a1);
				let a0_3 = gl_mul(a0_2, a0);
				let a1_3 = gl_mul(a1_2, a1);
				let a0_4 = gl_mul(a0_2, a0_2);
				let a1_4 = gl_mul(a1_2, a1_2);
				v0[0] = vsetq_lane_u64::<0>(gl_mul(a0_3, a0_4), v0[0]);
				v1[0] = vsetq_lane_u64::<0>(gl_mul(a1_3, a1_4), v1[0]);
				mds_layer_vec(&mut v0, consts);
				mds_layer_vec(&mut v1, consts);
			}
			store_state(&v0, &mut states[0]);
			store_state(&v1, &mut states[1]);

			for rc in &TERMINAL_FULL_ROUND_CONSTANTS {
				full_round_fast(&mut states[0], rc, consts);
				full_round_fast(&mut states[1], rc, consts);
			}
		}
	}

	/// 4-way permutation: scalar full S-box + NEON MDS + 4-way NEON partial rounds.
	#[inline(always)]
	pub fn permute_4_fast(states: &mut [[u64; WIDTH]; 4]) {
		// SAFETY: `target_feature = "neon"` guaranteed by cfg.
		unsafe {
			let consts = load_consts();
			for rc in &INITIAL_FULL_ROUND_CONSTANTS {
				for st in states.iter_mut() {
					full_round_fast(st, rc, consts);
				}
			}

			let mut v0 = load_state(&states[0]);
			let mut v1 = load_state(&states[1]);
			let mut v2 = load_state(&states[2]);
			let mut v3 = load_state(&states[3]);
			for rc in &PARTIAL_ROUND_CONSTANTS {
				let rcp = rc.as_ptr();
				for i in 0..6 {
					let c = vld1q_u64(rcp.add(2 * i));
					v0[i] = add_canon_u64x2(v0[i], c);
					v1[i] = add_canon_u64x2(v1[i], c);
					v2[i] = add_canon_u64x2(v2[i], c);
					v3[i] = add_canon_u64x2(v3[i], c);
				}
				let a0 = vgetq_lane_u64::<0>(v0[0]);
				let a1 = vgetq_lane_u64::<0>(v1[0]);
				let a2 = vgetq_lane_u64::<0>(v2[0]);
				let a3 = vgetq_lane_u64::<0>(v3[0]);

				let a0_2 = gl_mul(a0, a0);
				let a1_2 = gl_mul(a1, a1);
				let a2_2 = gl_mul(a2, a2);
				let a3_2 = gl_mul(a3, a3);

				let a0_3 = gl_mul(a0_2, a0);
				let a1_3 = gl_mul(a1_2, a1);
				let a2_3 = gl_mul(a2_2, a2);
				let a3_3 = gl_mul(a3_2, a3);

				let a0_4 = gl_mul(a0_2, a0_2);
				let a1_4 = gl_mul(a1_2, a1_2);
				let a2_4 = gl_mul(a2_2, a2_2);
				let a3_4 = gl_mul(a3_2, a3_2);

				v0[0] = vsetq_lane_u64::<0>(gl_mul(a0_3, a0_4), v0[0]);
				v1[0] = vsetq_lane_u64::<0>(gl_mul(a1_3, a1_4), v1[0]);
				v2[0] = vsetq_lane_u64::<0>(gl_mul(a2_3, a2_4), v2[0]);
				v3[0] = vsetq_lane_u64::<0>(gl_mul(a3_3, a3_4), v3[0]);

				mds_layer_vec(&mut v0, consts);
				mds_layer_vec(&mut v1, consts);
				mds_layer_vec(&mut v2, consts);
				mds_layer_vec(&mut v3, consts);
			}
			store_state(&v0, &mut states[0]);
			store_state(&v1, &mut states[1]);
			store_state(&v2, &mut states[2]);
			store_state(&v3, &mut states[3]);

			for rc in &TERMINAL_FULL_ROUND_CONSTANTS {
				for st in states.iter_mut() {
					full_round_fast(st, rc, consts);
				}
			}
		}
	}

	#[inline(always)]
	unsafe fn mds_reduce([cumul_a, cumul_b]: [uint32x4_t; 2]) -> uint64x2_t {
		let mut lo = vreinterpretq_u64_u32(vuzp1q_u32(cumul_a, cumul_b));
		let mut hi = vreinterpretq_u64_u32(vuzp2q_u32(cumul_a, cumul_b));
		hi = vsraq_n_u64::<16>(hi, lo);
		lo = vsliq_n_u64::<16>(lo, hi);
		let hi_u8 = vreinterpretq_u8_u64(hi);
		let top_idx =
			transmute::<[u8; 8], uint8x8_t>([0x06, 0x07, 0xff, 0xff, 0x0e, 0x0f, 0xff, 0xff]);
		let top = vreinterpret_u32_u8(vqtbl1_u8(hi_u8, top_idx));
		let adj_lo = vmlal_n_u32(lo, top, EPS as u32);
		let wraparound_mask = vcgtq_u64(lo, adj_lo);
		vsraq_n_u64::<32>(adj_lo, wraparound_mask)
	}

	#[inline(always)]
	unsafe fn load_consts() -> uint32x4_t {
		let mut consts: uint32x4_t = transmute::<[u32; 4], _>([2, 4, 8, 16]);
		asm!(
			"/* {0:v} */",
			inout(vreg) consts,
			options(pure, nomem, nostack, preserves_flags),
		);
		consts
	}

	/// Pure NEON 12x12 circulant+diag MDS operating directly on `[uint64x2_t; 6]` with zero GPR
	/// transfers.
	#[inline(always)]
	unsafe fn mds_layer_vec(v: &mut [uint64x2_t; 6], consts: uint32x4_t) {
		let u0 = vreinterpretq_u16_u64(v[0]);
		let u1 = vreinterpretq_u16_u64(v[1]);
		let u2 = vreinterpretq_u16_u64(v[2]);
		let u3 = vreinterpretq_u16_u64(v[3]);
		let u4 = vreinterpretq_u16_u64(v[4]);
		let u5 = vreinterpretq_u16_u64(v[5]);

		let lanes: [uint16x4_t; 12] = [
			vget_low_u16(u0),
			vget_high_u16(u0),
			vget_low_u16(u1),
			vget_high_u16(u1),
			vget_low_u16(u2),
			vget_high_u16(u2),
			vget_low_u16(u3),
			vget_high_u16(u3),
			vget_low_u16(u4),
			vget_high_u16(u4),
			vget_low_u16(u5),
			vget_high_u16(u5),
		];

		let mut state_fft = [vdupq_n_u32(0); 12];
		for i in 0..3 {
			let x0 = lanes[i];
			let x1 = lanes[i + 3];
			let x2 = lanes[i + 6];
			let x3 = lanes[i + 9];

			let y0 = vaddl_u16(x0, x2);
			let y1 = vaddl_u16(x1, x3);
			let y2 = vsubl_u16(x0, x2);
			let y3 = vsubl_u16(x1, x3);

			state_fft[i] = vaddq_u32(y0, y1);
			state_fft[i + 3] = vsubq_u32(y0, y1);
			state_fft[i + 6] = y2;
			state_fft[i + 9] = y3;
		}

		{
			let x0 = state_fft[0];
			let x1 = state_fft[1];
			let x2 = state_fft[2];
			let t = vshlq_n_u32::<4>(x0);
			let u = vaddq_u32(x1, x2);
			let y0 = vshlq_n_u32::<4>(u);
			let y1 = vmlaq_laneq_u32::<3>(t, x2, consts);
			let y2 = vmlaq_laneq_u32::<3>(t, x1, consts);
			state_fft[0] = vaddq_u32(y0, y1);
			state_fft[1] = vaddq_u32(y1, y2);
			state_fft[2] = vaddq_u32(y0, y2);
		}

		{
			let x0 = state_fft[3];
			let x1 = state_fft[4];
			let x2 = state_fft[5];
			state_fft[3] = vmlsq_laneq_u32::<2>(vmlaq_laneq_u32::<0>(x0, x1, consts), x2, consts);
			state_fft[4] = vmlaq_laneq_u32::<0>(vmlaq_laneq_u32::<2>(x1, x0, consts), x2, consts);
			state_fft[5] = vmlsq_laneq_u32::<0>(x2, vmlsq_laneq_u32::<1>(x0, x1, consts), consts);
		}

		{
			let x0r = state_fft[6];
			let x1r = state_fft[7];
			let x2r = state_fft[8];
			let x0i = state_fft[9];
			let x1i = state_fft[10];
			let x2i = state_fft[11];

			let r0rr = vaddq_u32(vmlaq_laneq_u32::<0>(x1r, x0r, consts), x2r);
			let r1rr = vmlaq_laneq_u32::<0>(x2r, vmlsq_laneq_u32::<0>(x1r, x0r, consts), consts);
			let r2rr = vmlsq_laneq_u32::<0>(x2r, vmlsq_laneq_u32::<1>(x1r, x0r, consts), consts);

			let r0ri = vmlsq_laneq_u32::<1>(vmlaq_laneq_u32::<3>(x0i, x1i, consts), x2i, consts);
			let r1ri = vmlsq_laneq_u32::<3>(vsubq_u32(x0i, x1i), x2i, consts);
			let r2ri = vsubq_u32(vaddq_u32(x0i, x1i), x2i);

			let r0r = vsubq_u32(r0rr, r0ri);
			let r1r = vaddq_u32(r1rr, r1ri);
			let r2r = vmlaq_laneq_u32::<0>(r2ri, r2rr, consts);

			let r0ir = vmlsq_laneq_u32::<1>(vmlaq_laneq_u32::<3>(x0r, x1r, consts), x2r, consts);
			let r1ir = vmlaq_laneq_u32::<3>(vsubq_u32(x1r, x0r), x2r, consts);
			let r2ir = vsubq_u32(x2r, vaddq_u32(x0r, x1r));

			let r0ii = vaddq_u32(vmlaq_laneq_u32::<0>(x1i, x0i, consts), x2i);
			let r1ii = vmlaq_laneq_u32::<0>(x2i, vmlsq_laneq_u32::<0>(x1i, x0i, consts), consts);
			let r2ii = vmlsq_laneq_u32::<0>(x2i, vmlsq_laneq_u32::<1>(x1i, x0i, consts), consts);

			let r0i = vaddq_u32(r0ir, r0ii);
			let r1i = vaddq_u32(r1ir, r1ii);
			let r2i = vmlaq_laneq_u32::<0>(r2ir, r2ii, consts);

			state_fft[6] = r0r;
			state_fft[7] = r1r;
			state_fft[8] = r2r;
			state_fft[9] = r0i;
			state_fft[10] = r1i;
			state_fft[11] = r2i;
		}

		for i in 0..3 {
			let z0 = state_fft[i];
			let z1 = state_fft[i + 3];
			let z2 = state_fft[i + 6];
			let z3 = state_fft[i + 9];

			let y0 = vsubq_u32(z0, z1);
			let y1 = vaddq_u32(z0, z1);

			state_fft[i] = vaddq_u32(y0, z2);
			state_fft[i + 3] = vaddq_u32(y1, z3);
			state_fft[i + 6] = vsubq_u32(y0, z2);
			state_fft[i + 9] = vsubq_u32(y1, z3);
		}

		state_fft[0] = vmlal_laneq_u16::<4>(state_fft[0], lanes[0], vreinterpretq_u16_u32(consts));

		for i in 0..6 {
			v[i] = mds_reduce([state_fft[2 * i], state_fft[2 * i + 1]]);
		}
	}

	#[inline(always)]
	unsafe fn load_state(s: &[u64; WIDTH]) -> [uint64x2_t; 6] {
		let p = s.as_ptr();
		[
			vld1q_u64(p),
			vld1q_u64(p.add(2)),
			vld1q_u64(p.add(4)),
			vld1q_u64(p.add(6)),
			vld1q_u64(p.add(8)),
			vld1q_u64(p.add(10)),
		]
	}

	#[inline(always)]
	unsafe fn store_state(v: &[uint64x2_t; 6], s: &mut [u64; WIDTH]) {
		let p = s.as_mut_ptr();
		vst1q_u64(p, v[0]);
		vst1q_u64(p.add(2), v[1]);
		vst1q_u64(p.add(4), v[2]);
		vst1q_u64(p.add(6), v[3]);
		vst1q_u64(p.add(8), v[4]);
		vst1q_u64(p.add(10), v[5]);
	}

	#[inline(always)]
	pub fn mds_layer(s: &mut [u64; WIDTH]) {
		// SAFETY: `target_feature = "neon"` guaranteed by cfg; `s` has 12 valid `u64`s.
		unsafe {
			let consts = load_consts();
			let mut v = load_state(s);
			mds_layer_vec(&mut v, consts);
			store_state(&v, s);
		}
	}
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
fn mds_layer(s: &mut [u64; WIDTH]) {
	neon_mds::mds_layer(s);
}

#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
mod portable_mds {
	use super::{gl_add, reduce96, WIDTH};

	const MDS_FREQ_BLOCK_ONE: [i64; 3] = [16, 32, 16];
	const MDS_FREQ_BLOCK_TWO: [(i64, i64); 3] = [(2, -1), (-4, 1), (16, 1)];
	const MDS_FREQ_BLOCK_THREE: [i64; 3] = [-1, -8, 2];

	#[inline(always)]
	const fn fft2_real(x: [u64; 2]) -> [i64; 2] {
		[x[0] as i64 + x[1] as i64, x[0] as i64 - x[1] as i64]
	}

	#[inline(always)]
	const fn ifft2_real_unreduced(y: [i64; 2]) -> [u64; 2] {
		[(y[0] + y[1]) as u64, (y[0] - y[1]) as u64]
	}

	#[inline(always)]
	const fn fft4_real(x: [u64; 4]) -> (i64, (i64, i64), i64) {
		let [z0, z2] = fft2_real([x[0], x[2]]);
		let [z1, z3] = fft2_real([x[1], x[3]]);
		(z0 + z1, (z2, -z3), z0 - z1)
	}

	#[inline(always)]
	const fn ifft4_real_unreduced(y: (i64, (i64, i64), i64)) -> [u64; 4] {
		let z0 = y.0 + y.2;
		let z1 = y.0 - y.2;
		let z2 = y.1 .0;
		let z3 = -y.1 .1;
		let [x0, x2] = ifft2_real_unreduced([z0, z2]);
		let [x1, x3] = ifft2_real_unreduced([z1, z3]);
		[x0, x1, x2, x3]
	}

	#[inline(always)]
	const fn block1(x: [i64; 3], y: [i64; 3]) -> [i64; 3] {
		let [x0, x1, x2] = x;
		let [y0, y1, y2] = y;
		[x0 * y0 + x1 * y2 + x2 * y1, x0 * y1 + x1 * y0 + x2 * y2, x0 * y2 + x1 * y1 + x2 * y0]
	}

	#[inline(always)]
	const fn block2(x: [(i64, i64); 3], y: [(i64, i64); 3]) -> [(i64, i64); 3] {
		let [(x0r, x0i), (x1r, x1i), (x2r, x2i)] = x;
		let [(y0r, y0i), (y1r, y1i), (y2r, y2i)] = y;
		let x0s = x0r + x0i;
		let x1s = x1r + x1i;
		let x2s = x2r + x2i;
		let y0s = y0r + y0i;
		let y1s = y1r + y1i;
		let y2s = y2r + y2i;

		let m0 = (x0r * y0r, x0i * y0i);
		let m1 = (x1r * y2r, x1i * y2i);
		let m2 = (x2r * y1r, x2i * y1i);
		let z0 = (
			(m0.0 - m0.1) + (x1s * y2s - m1.0 - m1.1) + (x2s * y1s - m2.0 - m2.1),
			(x0s * y0s - m0.0 - m0.1) + (-m1.0 + m1.1) + (-m2.0 + m2.1),
		);

		let m0 = (x0r * y1r, x0i * y1i);
		let m1 = (x1r * y0r, x1i * y0i);
		let m2 = (x2r * y2r, x2i * y2i);
		let z1 = (
			(m0.0 - m0.1) + (m1.0 - m1.1) + (x2s * y2s - m2.0 - m2.1),
			(x0s * y1s - m0.0 - m0.1) + (x1s * y0s - m1.0 - m1.1) + (-m2.0 + m2.1),
		);

		let m0 = (x0r * y2r, x0i * y2i);
		let m1 = (x1r * y1r, x1i * y1i);
		let m2 = (x2r * y0r, x2i * y0i);
		let z2 = (
			(m0.0 - m0.1) + (m1.0 - m1.1) + (m2.0 - m2.1),
			(x0s * y2s - m0.0 - m0.1) + (x1s * y1s - m1.0 - m1.1) + (x2s * y0s - m2.0 - m2.1),
		);

		[z0, z1, z2]
	}

	#[inline(always)]
	const fn block3(x: [i64; 3], y: [i64; 3]) -> [i64; 3] {
		let [x0, x1, x2] = x;
		let [y0, y1, y2] = y;
		[x0 * y0 - x1 * y2 - x2 * y1, x0 * y1 + x1 * y0 - x2 * y2, x0 * y2 + x1 * y1 + x2 * y0]
	}

	#[inline(always)]
	const fn mds_multiply_freq(state: [u64; 12]) -> [u64; 12] {
		let [s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11] = state;
		let (u0, u1, u2) = fft4_real([s0, s3, s6, s9]);
		let (u4, u5, u6) = fft4_real([s1, s4, s7, s10]);
		let (u8, u9, u10) = fft4_real([s2, s5, s8, s11]);

		let [v0, v4, v8] = block1([u0, u4, u8], MDS_FREQ_BLOCK_ONE);
		let [v1, v5, v9] = block2([u1, u5, u9], MDS_FREQ_BLOCK_TWO);
		let [v2, v6, v10] = block3([u2, u6, u10], MDS_FREQ_BLOCK_THREE);

		let [s0, s3, s6, s9] = ifft4_real_unreduced((v0, v1, v2));
		let [s1, s4, s7, s10] = ifft4_real_unreduced((v4, v5, v6));
		let [s2, s5, s8, s11] = ifft4_real_unreduced((v8, v9, v10));
		[s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11]
	}

	#[inline(always)]
	pub fn mds_layer(s: &mut [u64; WIDTH]) {
		let mut sl = [0u64; WIDTH];
		let mut sh = [0u64; WIDTH];
		for i in 0..WIDTH {
			sl[i] = (s[i] as u32) as u64;
			sh[i] = s[i] >> 32;
		}
		let rl = mds_multiply_freq(sl);
		let rh = mds_multiply_freq(sh);
		let s0_orig = s[0];
		for i in 0..WIDTH {
			let v = (rl[i] as u128) + ((rh[i] as u128) << 32);
			s[i] = reduce96(v as u64, (v >> 64) as u32);
		}
		let diag = (s0_orig as u128) * 8;
		s[0] = gl_add(s[0], reduce96(diag as u64, (diag >> 64) as u32));
	}
}

#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
#[inline(always)]
fn mds_layer(s: &mut [u64; WIDTH]) {
	portable_mds::mds_layer(s);
}

// ============================================================================
// x86_64 AVX2 vertical 4-way Poseidon1 (`[__m256i; 12]`, runtime feature dispatch)
// ============================================================================

#[cfg(target_arch = "x86_64")]
mod avx2_poseidon {
	use super::{
		EPS, INITIAL_FULL_ROUND_CONSTANTS, P, PARTIAL_ROUND_CONSTANTS,
		TERMINAL_FULL_ROUND_CONSTANTS, WIDTH,
	};
	use core::arch::x86_64::*;

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn shift(x: __m256i) -> __m256i {
		_mm256_xor_si256(x, _mm256_set1_epi64x(i64::MIN))
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn canonicalize_s(x_s: __m256i) -> __m256i {
		let shifted_order = _mm256_set1_epi64x((P ^ (i64::MIN as u64)) as i64);
		let eps = _mm256_set1_epi64x(EPS as i64);
		let mask = _mm256_cmpgt_epi64(shifted_order, x_s);
		let wrap = _mm256_andnot_si256(mask, eps);
		_mm256_add_epi64(x_s, wrap)
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn add_no_double_overflow_64_64s_s(x: __m256i, y_s: __m256i) -> __m256i {
		let res_wrapped_s = _mm256_add_epi64(x, y_s);
		let mask = _mm256_cmpgt_epi64(y_s, res_wrapped_s);
		let wrap = _mm256_srli_epi64::<32>(mask);
		_mm256_add_epi64(res_wrapped_s, wrap)
	}

	/// Addition modulo `P` for arbitrary non-canonical 64-bit Goldilocks inputs.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn add_avx2(x: __m256i, y: __m256i) -> __m256i {
		let y_s = canonicalize_s(shift(y));
		shift(add_no_double_overflow_64_64s_s(x, y_s))
	}

	/// Addition of `x_s` (pre-shifted by `2^63`) and `y <= 0xFFFF_FFFF_0000_0000` (all canonical
	/// Goldilocks values `< P` satisfy this bound). Returns shifted result.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn add_small_64s_64_s(x_s: __m256i, y: __m256i) -> __m256i {
		let res_wrapped_s = _mm256_add_epi64(x_s, y);
		let mask = _mm256_cmpgt_epi32(x_s, res_wrapped_s);
		let wrap = _mm256_srli_epi64::<32>(mask);
		_mm256_add_epi64(res_wrapped_s, wrap)
	}

	/// Subtraction `x_s - y` where `x_s` is shifted by `2^63` and `y <= 0xFFFF_FFFF_0000_0000`.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn sub_small_64s_64_s(x_s: __m256i, y: __m256i) -> __m256i {
		let res_wrapped_s = _mm256_sub_epi64(x_s, y);
		let mask = _mm256_cmpgt_epi32(res_wrapped_s, x_s);
		let wrap = _mm256_srli_epi64::<32>(mask);
		_mm256_sub_epi64(res_wrapped_s, wrap)
	}

	/// Add a canonical Goldilocks constant `rc < P` to 4 lanes in parallel.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn add_canon_avx2(x: __m256i, rc: u64) -> __m256i {
		shift(add_small_64s_64_s(shift(x), _mm256_set1_epi64x(rc as i64)))
	}

	/// Full 64x64 -> 128-bit product across 4 lanes (`(hi, lo)`).
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn mul64_64(x: __m256i, y: __m256i) -> (__m256i, __m256i) {
		let eps = _mm256_set1_epi64x(EPS as i64);
		let x_hi = _mm256_castps_si256(_mm256_movehdup_ps(_mm256_castsi256_ps(x)));
		let y_hi = _mm256_castps_si256(_mm256_movehdup_ps(_mm256_castsi256_ps(y)));

		let mul_ll = _mm256_mul_epu32(x, y);
		let mul_lh = _mm256_mul_epu32(x, y_hi);
		let mul_hl = _mm256_mul_epu32(x_hi, y);
		let mul_hh = _mm256_mul_epu32(x_hi, y_hi);

		let mul_ll_hi = _mm256_srli_epi64::<32>(mul_ll);
		let t0 = _mm256_add_epi64(mul_hl, mul_ll_hi);
		let t0_lo = _mm256_and_si256(t0, eps);
		let t0_hi = _mm256_srli_epi64::<32>(t0);
		let t1 = _mm256_add_epi64(mul_lh, t0_lo);
		let t2 = _mm256_add_epi64(mul_hh, t0_hi);
		let t1_hi = _mm256_srli_epi64::<32>(t1);
		let res_hi = _mm256_add_epi64(t2, t1_hi);

		let t1_lo = _mm256_castps_si256(_mm256_moveldup_ps(_mm256_castsi256_ps(t1)));
		let res_lo = _mm256_blend_epi32::<0xaa>(mul_ll, t1_lo);
		(res_hi, res_lo)
	}

	/// Full 64-bit squaring across 4 lanes (`(hi, lo)`), saving 1 `vpmuludq`.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn square64(x: __m256i) -> (__m256i, __m256i) {
		let x_hi = _mm256_castps_si256(_mm256_movehdup_ps(_mm256_castsi256_ps(x)));

		let mul_ll = _mm256_mul_epu32(x, x);
		let mul_lh = _mm256_mul_epu32(x, x_hi);
		let mul_hh = _mm256_mul_epu32(x_hi, x_hi);

		let mul_ll_hi = _mm256_srli_epi64::<33>(mul_ll);
		let t0 = _mm256_add_epi64(mul_lh, mul_ll_hi);
		let t0_hi = _mm256_srli_epi64::<31>(t0);
		let res_hi = _mm256_add_epi64(mul_hh, t0_hi);

		let mul_lh_lo = _mm256_slli_epi64::<33>(mul_lh);
		let res_lo = _mm256_add_epi64(mul_ll, mul_lh_lo);
		(res_hi, res_lo)
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn reduce128_avx2((hi0, lo0): (__m256i, __m256i)) -> __m256i {
		let eps = _mm256_set1_epi64x(EPS as i64);
		let lo0_s = shift(lo0);
		let hi_hi0 = _mm256_srli_epi64::<32>(hi0);
		let lo1_s = sub_small_64s_64_s(lo0_s, hi_hi0);
		let t1 = _mm256_mul_epu32(hi0, eps);
		shift(add_small_64s_64_s(lo1_s, t1))
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn mul_avx2(x: __m256i, y: __m256i) -> __m256i {
		reduce128_avx2(mul64_64(x, y))
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn sq_avx2(x: __m256i) -> __m256i {
		reduce128_avx2(square64(x))
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn exp7_avx2(x: __m256i) -> __m256i {
		let x2 = sq_avx2(x);
		let x3 = mul_avx2(x, x2);
		let x4 = sq_avx2(x2);
		mul_avx2(x3, x4)
	}

	// ---- Zero-multiply shift-and-add 3x4 FFT MDS in vertical 4-way AVX2 ----

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn fft4_real_avx2(x: [__m256i; 4]) -> (__m256i, (__m256i, __m256i), __m256i) {
		let z0 = _mm256_add_epi64(x[0], x[2]);
		let z2 = _mm256_sub_epi64(x[0], x[2]);
		let z1 = _mm256_add_epi64(x[1], x[3]);
		let z3 = _mm256_sub_epi64(x[1], x[3]);
		let neg_z3 = _mm256_sub_epi64(_mm256_setzero_si256(), z3);
		(_mm256_add_epi64(z0, z1), (z2, neg_z3), _mm256_sub_epi64(z0, z1))
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn ifft4_real_unreduced_avx2(y: (__m256i, (__m256i, __m256i), __m256i)) -> [__m256i; 4] {
		let z0 = _mm256_add_epi64(y.0, y.2);
		let z1 = _mm256_sub_epi64(y.0, y.2);
		let z2 = y.1 .0;
		let z3 = _mm256_sub_epi64(_mm256_setzero_si256(), y.1 .1);
		[
			_mm256_add_epi64(z0, z2),
			_mm256_add_epi64(z1, z3),
			_mm256_sub_epi64(z0, z2),
			_mm256_sub_epi64(z1, z3),
		]
	}

	/// `MDS_FREQ_BLOCK_ONE = [16, 32, 16]` using shifts only.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn block1_avx2([x0, x1, x2]: [__m256i; 3]) -> [__m256i; 3] {
		let x0_2 = _mm256_slli_epi64::<1>(x0);
		let x1_2 = _mm256_slli_epi64::<1>(x1);
		let x2_2 = _mm256_slli_epi64::<1>(x2);
		[
			_mm256_slli_epi64::<4>(_mm256_add_epi64(_mm256_add_epi64(x0, x1), x2_2)),
			_mm256_slli_epi64::<4>(_mm256_add_epi64(_mm256_add_epi64(x1, x2), x0_2)),
			_mm256_slli_epi64::<4>(_mm256_add_epi64(_mm256_add_epi64(x0, x2), x1_2)),
		]
	}

	/// `MDS_FREQ_BLOCK_TWO = [(2, -1), (-4, 1), (16, 1)]` using shifts and adds/subs only.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn block2_avx2(x: [(__m256i, __m256i); 3]) -> [(__m256i, __m256i); 3] {
		let [(x0r, x0i), (x1r, x1i), (x2r, x2i)] = x;
		let a = _mm256_add_epi64;
		let s = _mm256_sub_epi64;

		let x0r_2 = _mm256_slli_epi64::<1>(x0r);
		let x0i_2 = _mm256_slli_epi64::<1>(x0i);
		let x0r_4 = _mm256_slli_epi64::<2>(x0r);
		let x0i_4 = _mm256_slli_epi64::<2>(x0i);
		let x0r_16 = _mm256_slli_epi64::<4>(x0r);
		let x0i_16 = _mm256_slli_epi64::<4>(x0i);

		let x1r_2 = _mm256_slli_epi64::<1>(x1r);
		let x1i_2 = _mm256_slli_epi64::<1>(x1i);
		let x1r_4 = _mm256_slli_epi64::<2>(x1r);
		let x1i_4 = _mm256_slli_epi64::<2>(x1i);
		let x1r_16 = _mm256_slli_epi64::<4>(x1r);
		let x1i_16 = _mm256_slli_epi64::<4>(x1i);

		let x2r_2 = _mm256_slli_epi64::<1>(x2r);
		let x2i_2 = _mm256_slli_epi64::<1>(x2i);
		let x2r_4 = _mm256_slli_epi64::<2>(x2r);
		let x2i_4 = _mm256_slli_epi64::<2>(x2i);
		let x2r_16 = _mm256_slli_epi64::<4>(x2r);
		let x2i_16 = _mm256_slli_epi64::<4>(x2i);

		// z0r = (2*x0r + x0i) + (x1r + 16*x1i) + (x2r - 4*x2i)
		let z0r = a(a(a(x0r_2, x0i), a(x1r, x1i_16)), s(x2r, x2i_4));
		// z0i = (2*x0i - x0r) - (16*x1r - x1i) + (4*x2r + x2i)
		let z0i = a(s(s(x0i_2, x0r), s(x1r_16, x1i)), a(x2r_4, x2i));

		// z1r = (-4*x0r - x0i) + (2*x1r + x1i) + (x2r + 16*x2i)
		let z1r = s(a(a(x1r_2, x1i), a(x2r, x2i_16)), a(x0r_4, x0i));
		// z1i = (x0r - 4*x0i) + (2*x1i - x1r) - (16*x2r - x2i)
		let z1i = s(a(s(x0r, x0i_4), s(x1i_2, x1r)), s(x2r_16, x2i));

		// z2r = (16*x0r - x0i) - (4*x1r + x1i) + (2*x2r + x2i)
		let z2r = a(s(s(x0r_16, x0i), a(x1r_4, x1i)), a(x2r_2, x2i));
		// z2i = (x0r + 16*x0i) + (x1r - 4*x1i) + (2*x2i - x2r)
		let z2i = a(a(a(x0r, x0i_16), s(x1r, x1i_4)), s(x2i_2, x2r));

		[(z0r, z0i), (z1r, z1i), (z2r, z2i)]
	}

	/// `MDS_FREQ_BLOCK_THREE = [-1, -8, 2]` using shifts and subs only.
	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn block3_avx2([x0, x1, x2]: [__m256i; 3]) -> [__m256i; 3] {
		let s = _mm256_sub_epi64;
		let z = _mm256_setzero_si256();
		// z0 = 8*x2 - 2*x1 - x0
		let z0 = s(s(_mm256_slli_epi64::<3>(x2), _mm256_slli_epi64::<1>(x1)), x0);
		// z1 = -8*x0 - x1 - 2*x2
		let z1 = s(s(s(z, _mm256_slli_epi64::<3>(x0)), x1), _mm256_slli_epi64::<1>(x2));
		// z2 = 2*x0 - 8*x1 - x2
		let z2 = s(s(_mm256_slli_epi64::<1>(x0), _mm256_slli_epi64::<3>(x1)), x2);
		[z0, z1, z2]
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn mds_multiply_freq_avx2(state: [__m256i; WIDTH]) -> [__m256i; WIDTH] {
		let [s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11] = state;
		let (u0, u1, u2) = fft4_real_avx2([s0, s3, s6, s9]);
		let (u4, u5, u6) = fft4_real_avx2([s1, s4, s7, s10]);
		let (u8, u9, u10) = fft4_real_avx2([s2, s5, s8, s11]);

		let [v0, v4, v8] = block1_avx2([u0, u4, u8]);
		let [v1, v5, v9] = block2_avx2([u1, u5, u9]);
		let [v2, v6, v10] = block3_avx2([u2, u6, u10]);

		let [s0, s3, s6, s9] = ifft4_real_unreduced_avx2((v0, v1, v2));
		let [s1, s4, s7, s10] = ifft4_real_unreduced_avx2((v4, v5, v6));
		let [s2, s5, s8, s11] = ifft4_real_unreduced_avx2((v8, v9, v10));
		[s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11]
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	unsafe fn mds_layer_avx2(v: &mut [__m256i; WIDTH]) {
		let eps = _mm256_set1_epi64x(EPS as i64);
		let s0_orig = v[0];
		let mut sl = [_mm256_setzero_si256(); WIDTH];
		let mut sh = [_mm256_setzero_si256(); WIDTH];
		for i in 0..WIDTH {
			sl[i] = _mm256_and_si256(v[i], eps);
			sh[i] = _mm256_srli_epi64::<32>(v[i]);
		}
		let rl = mds_multiply_freq_avx2(sl);
		let rh = mds_multiply_freq_avx2(sh);
		for i in 0..WIDTH {
			let rl_s = shift(rl[i]);
			let rh_lo = _mm256_slli_epi64::<32>(rh[i]);
			let rh_hi = _mm256_srli_epi64::<32>(rh[i]);
			let sum_lo_s = _mm256_add_epi64(rl_s, rh_lo);
			let carry_mask = _mm256_cmpgt_epi64(rl_s, sum_lo_s);
			let sum_hi = _mm256_sub_epi64(rh_hi, carry_mask);
			let t1 = _mm256_mul_epu32(sum_hi, eps);
			v[i] = shift(add_small_64s_64_s(sum_lo_s, t1));
		}
		// Diagonal entry: MDS_MATRIX_DIAG[0] = 8.
		let d_lo = _mm256_slli_epi64::<3>(s0_orig);
		let d_hi = _mm256_srli_epi64::<61>(s0_orig);
		let d_t1 = _mm256_mul_epu32(d_hi, eps);
		let diag = shift(add_small_64s_64_s(shift(d_lo), d_t1));
		v[0] = add_avx2(v[0], diag);
	}

	/// Full 30-round vertical 4-way AVX2 Poseidon1 permutation across 4 independent states.
	#[target_feature(enable = "avx2")]
	pub unsafe fn permute_4_avx2(states: &mut [[u64; WIDTH]; 4]) {
		let mut v = [_mm256_setzero_si256(); WIDTH];
		for i in 0..WIDTH {
			v[i] = _mm256_set_epi64x(
				states[3][i] as i64,
				states[2][i] as i64,
				states[1][i] as i64,
				states[0][i] as i64,
			);
		}

		// 4 initial full rounds
		for rc in &INITIAL_FULL_ROUND_CONSTANTS {
			for i in 0..WIDTH {
				v[i] = exp7_avx2(add_canon_avx2(v[i], rc[i]));
			}
			mds_layer_avx2(&mut v);
		}

		// 22 partial rounds: 1 AVX2 x^7 + zero-multiply AVX2 3x4 FFT MDS
		for rc in &PARTIAL_ROUND_CONSTANTS {
			for i in 0..WIDTH {
				v[i] = add_canon_avx2(v[i], rc[i]);
			}
			v[0] = exp7_avx2(v[0]);
			mds_layer_avx2(&mut v);
		}

		// 4 terminal full rounds
		for rc in &TERMINAL_FULL_ROUND_CONSTANTS {
			for i in 0..WIDTH {
				v[i] = exp7_avx2(add_canon_avx2(v[i], rc[i]));
			}
			mds_layer_avx2(&mut v);
		}

		let mut tmp = [0u64; 4];
		for i in 0..WIDTH {
			_mm256_storeu_si256(tmp.as_mut_ptr().cast::<__m256i>(), v[i]);
			states[0][i] = tmp[0];
			states[1][i] = tmp[1];
			states[2][i] = tmp[2];
			states[3][i] = tmp[3];
		}
	}
}

/// Name of the active Poseidon1 SIMD backend on the current CPU (for diagnostics & tests).
pub fn active_simd_backend() -> &'static str {
	#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
	{
		return "aarch64-neon";
	}
	#[cfg(target_arch = "x86_64")]
	{
		#[cfg(target_feature = "avx2")]
		{
			return "x86_64-avx2-static";
		}
		#[cfg(all(not(target_feature = "avx2"), feature = "std"))]
		{
			if std::arch::is_x86_feature_detected!("avx2") {
				return "x86_64-avx2-dynamic";
			}
		}
	}
	#[allow(unreachable_code)]
	"portable-scalar"
}

#[inline(always)]
fn mds_partial_layer_init(s: &mut [u64; WIDTH]) {
	// Accumulate each output column in (u128, u32) -> 11 reductions instead of 121.
	let mut out = [0u64; WIDTH];
	out[0] = s[0];
	for c in 0..11 {
		let mut acc = (0u128, 0u32);
		for r in 0..11 {
			acc = add_u160(
				acc,
				(s[r + 1] as u128) * (FAST_PARTIAL_ROUND_INITIAL_MATRIX[r][c] as u128),
			);
		}
		out[c + 1] = reduce160(acc);
	}
	*s = out;
}

/// Fast single-state Poseidon1 permutation.
///
/// Uses Grassi fast-partial rounds (11-way ILP dot product overlaps `s[0]^7` latency on 1 state)
/// with NEON 3x4 FFT MDS on full rounds and column-wise u160 `mds_partial_layer_init`.
#[inline]
pub fn permute_1(s: &mut [u64; WIDTH]) {
	// 4 initial full rounds
	for rc in &INITIAL_FULL_ROUND_CONSTANTS {
		sbox_layer_full_1(s, rc);
		mds_layer(s);
	}

	// Partial rounds setup (11 reductions instead of 121)
	for i in 0..WIDTH {
		s[i] = gl_add_canon(s[i], FAST_PARTIAL_FIRST_ROUND_CONSTANT[i]);
	}
	mds_partial_layer_init(s);

	// 22 partial rounds: overlap 11-term dot product with serial `s[0]^7`
	for r in 0..N_PARTIAL_ROUNDS {
		let w = &FAST_PARTIAL_ROUND_W_HATS[r];
		let v = &FAST_PARTIAL_ROUND_VS[r];

		let mut d_sum = (0u128, 0u32);
		for i in 0..11 {
			d_sum = add_u160(d_sum, (s[i + 1] as u128) * (w[i] as u128));
		}

		let s0 = gl_add_canon(gl_exp7(s[0]), FAST_PARTIAL_ROUND_CONSTANTS[r]);
		d_sum = add_u160(d_sum, (s0 as u128) * MDS_00);
		s[0] = reduce160(d_sum);
		for i in 0..11 {
			s[i + 1] = gl_mul_add(s0, v[i], s[i + 1]);
		}
	}

	// 4 terminal full rounds
	for rc in &TERMINAL_FULL_ROUND_CONSTANTS {
		sbox_layer_full_1(s, rc);
		mds_layer(s);
	}
}

/// 2-way lockstep interleaved Poseidon1 permutation.
#[inline]
pub fn permute_2(states: &mut [[u64; WIDTH]; 2]) {
	#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
	{
		neon_mds::permute_2_fast(states);
	}
	#[cfg(target_arch = "x86_64")]
	{
		let has_avx2 = {
			#[cfg(target_feature = "avx2")]
			{
				true
			}
			#[cfg(all(not(target_feature = "avx2"), feature = "std"))]
			{
				std::arch::is_x86_feature_detected!("avx2")
			}
			#[cfg(all(not(target_feature = "avx2"), not(feature = "std")))]
			{
				false
			}
		};
		if has_avx2 {
			let mut padded = [states[0], states[1], [0u64; WIDTH], [0u64; WIDTH]];
			// SAFETY: AVX2 availability verified statically or via `is_x86_feature_detected!`.
			unsafe {
				avx2_poseidon::permute_4_avx2(&mut padded);
			}
			states[0] = padded[0];
			states[1] = padded[1];
			return;
		}
	}
	#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
	{
		for rc in &INITIAL_FULL_ROUND_CONSTANTS {
			sbox_layer_full_1(&mut states[0], rc);
			mds_layer(&mut states[0]);
			sbox_layer_full_1(&mut states[1], rc);
			mds_layer(&mut states[1]);
		}
		for i in 0..WIDTH {
			let c = FAST_PARTIAL_FIRST_ROUND_CONSTANT[i];
			states[0][i] = gl_add_canon(states[0][i], c);
			states[1][i] = gl_add_canon(states[1][i], c);
		}

		let mut out0 = [0u64; WIDTH];
		let mut out1 = [0u64; WIDTH];
		out0[0] = states[0][0];
		out1[0] = states[1][0];
		for c in 0..11 {
			let mut acc0 = (0u128, 0u32);
			let mut acc1 = (0u128, 0u32);
			for r in 0..11 {
				let m = FAST_PARTIAL_ROUND_INITIAL_MATRIX[r][c] as u128;
				acc0 = add_u160(acc0, (states[0][r + 1] as u128) * m);
				acc1 = add_u160(acc1, (states[1][r + 1] as u128) * m);
			}
			out0[c + 1] = reduce160(acc0);
			out1[c + 1] = reduce160(acc1);
		}
		states[0] = out0;
		states[1] = out1;

		for r in 0..N_PARTIAL_ROUNDS {
			let rc = FAST_PARTIAL_ROUND_CONSTANTS[r];
			let w = &FAST_PARTIAL_ROUND_W_HATS[r];
			let v = &FAST_PARTIAL_ROUND_VS[r];

			let a0 = states[0][0];
			let a1 = states[1][0];
			let a0_2 = gl_mul(a0, a0);
			let a1_2 = gl_mul(a1, a1);
			let a0_3 = gl_mul(a0_2, a0);
			let a1_3 = gl_mul(a1_2, a1);
			let a0_4 = gl_mul(a0_2, a0_2);
			let a1_4 = gl_mul(a1_2, a1_2);
			let s0_0 = gl_add_canon(gl_mul(a0_3, a0_4), rc);
			let s0_1 = gl_add_canon(gl_mul(a1_3, a1_4), rc);

			let mut d0 = ((s0_0 as u128) * MDS_00, 0u32);
			let mut d1 = ((s0_1 as u128) * MDS_00, 0u32);
			for i in 0..11 {
				let wi = w[i] as u128;
				let vi = v[i];
				let x0 = states[0][i + 1];
				let x1 = states[1][i + 1];
				d0 = add_u160(d0, (x0 as u128) * wi);
				d1 = add_u160(d1, (x1 as u128) * wi);
				states[0][i + 1] = gl_mul_add(s0_0, vi, x0);
				states[1][i + 1] = gl_mul_add(s0_1, vi, x1);
			}
			states[0][0] = reduce160(d0);
			states[1][0] = reduce160(d1);
		}

		for rc in &TERMINAL_FULL_ROUND_CONSTANTS {
			sbox_layer_full_1(&mut states[0], rc);
			mds_layer(&mut states[0]);
			sbox_layer_full_1(&mut states[1], rc);
			mds_layer(&mut states[1]);
		}
	}
}

/// 4-way lockstep interleaved Poseidon1 permutation.
#[inline]
pub fn permute_4(states: &mut [[u64; WIDTH]; 4]) {
	#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
	{
		neon_mds::permute_4_fast(states);
	}
	#[cfg(target_arch = "x86_64")]
	{
		let has_avx2 = {
			#[cfg(target_feature = "avx2")]
			{
				true
			}
			#[cfg(all(not(target_feature = "avx2"), feature = "std"))]
			{
				std::arch::is_x86_feature_detected!("avx2")
			}
			#[cfg(all(not(target_feature = "avx2"), not(feature = "std")))]
			{
				false
			}
		};
		if has_avx2 {
			// SAFETY: AVX2 availability verified statically or via `is_x86_feature_detected!`.
			unsafe {
				avx2_poseidon::permute_4_avx2(states);
			}
			return;
		}
	}
	#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
	{
		for rc in &INITIAL_FULL_ROUND_CONSTANTS {
			for st in states.iter_mut() {
				sbox_layer_full_1(st, rc);
				mds_layer(st);
			}
		}
		for i in 0..WIDTH {
			let c = FAST_PARTIAL_FIRST_ROUND_CONSTANT[i];
			states[0][i] = gl_add_canon(states[0][i], c);
			states[1][i] = gl_add_canon(states[1][i], c);
			states[2][i] = gl_add_canon(states[2][i], c);
			states[3][i] = gl_add_canon(states[3][i], c);
		}

		let mut out = [[0u64; WIDTH]; 4];
		for k in 0..4 {
			out[k][0] = states[k][0];
		}
		for c in 0..11 {
			let mut acc0 = (0u128, 0u32);
			let mut acc1 = (0u128, 0u32);
			let mut acc2 = (0u128, 0u32);
			let mut acc3 = (0u128, 0u32);
			for r in 0..11 {
				let m = FAST_PARTIAL_ROUND_INITIAL_MATRIX[r][c] as u128;
				acc0 = add_u160(acc0, (states[0][r + 1] as u128) * m);
				acc1 = add_u160(acc1, (states[1][r + 1] as u128) * m);
				acc2 = add_u160(acc2, (states[2][r + 1] as u128) * m);
				acc3 = add_u160(acc3, (states[3][r + 1] as u128) * m);
			}
			out[0][c + 1] = reduce160(acc0);
			out[1][c + 1] = reduce160(acc1);
			out[2][c + 1] = reduce160(acc2);
			out[3][c + 1] = reduce160(acc3);
		}
		*states = out;

		for r in 0..N_PARTIAL_ROUNDS {
			let rc = FAST_PARTIAL_ROUND_CONSTANTS[r];

			let a0 = states[0][0];
			let a1 = states[1][0];
			let a2 = states[2][0];
			let a3 = states[3][0];

			let a0_2 = gl_mul(a0, a0);
			let a1_2 = gl_mul(a1, a1);
			let a2_2 = gl_mul(a2, a2);
			let a3_2 = gl_mul(a3, a3);

			let a0_3 = gl_mul(a0_2, a0);
			let a1_3 = gl_mul(a1_2, a1);
			let a2_3 = gl_mul(a2_2, a2);
			let a3_3 = gl_mul(a3_2, a3);

			let a0_4 = gl_mul(a0_2, a0_2);
			let a1_4 = gl_mul(a1_2, a1_2);
			let a2_4 = gl_mul(a2_2, a2_2);
			let a3_4 = gl_mul(a3_2, a3_2);

			let s0_0 = gl_add_canon(gl_mul(a0_3, a0_4), rc);
			let s0_1 = gl_add_canon(gl_mul(a1_3, a1_4), rc);
			let s0_2 = gl_add_canon(gl_mul(a2_3, a2_4), rc);
			let s0_3 = gl_add_canon(gl_mul(a3_3, a3_4), rc);

			let w = &FAST_PARTIAL_ROUND_W_HATS[r];
			let v = &FAST_PARTIAL_ROUND_VS[r];

			let mut d0 = ((s0_0 as u128) * MDS_00, 0u32);
			let mut d1 = ((s0_1 as u128) * MDS_00, 0u32);
			let mut d2 = ((s0_2 as u128) * MDS_00, 0u32);
			let mut d3 = ((s0_3 as u128) * MDS_00, 0u32);

			for i in 0..11 {
				let wi = w[i] as u128;
				let vi = v[i];
				let x0 = states[0][i + 1];
				let x1 = states[1][i + 1];
				let x2 = states[2][i + 1];
				let x3 = states[3][i + 1];

				d0 = add_u160(d0, (x0 as u128) * wi);
				d1 = add_u160(d1, (x1 as u128) * wi);
				d2 = add_u160(d2, (x2 as u128) * wi);
				d3 = add_u160(d3, (x3 as u128) * wi);

				states[0][i + 1] = gl_mul_add(s0_0, vi, x0);
				states[1][i + 1] = gl_mul_add(s0_1, vi, x1);
				states[2][i + 1] = gl_mul_add(s0_2, vi, x2);
				states[3][i + 1] = gl_mul_add(s0_3, vi, x3);
			}
			states[0][0] = reduce160(d0);
			states[1][0] = reduce160(d1);
			states[2][0] = reduce160(d2);
			states[3][0] = reduce160(d3);
		}

		for rc in &TERMINAL_FULL_ROUND_CONSTANTS {
			for st in states.iter_mut() {
				sbox_layer_full_1(st, rc);
				mds_layer(st);
			}
		}
	}
}

// ============================================================================
// Overwrite-mode Poseidon1 sponge helpers (bit-exact with `PoseidonHash`)
// ============================================================================

#[inline(always)]
pub fn hash_to_u64s(h: &HashOut<F>) -> [u64; 4] {
	[
		h.elements[0].to_canonical_u64(),
		h.elements[1].to_canonical_u64(),
		h.elements[2].to_canonical_u64(),
		h.elements[3].to_canonical_u64(),
	]
}

#[inline(always)]
pub fn u64s_to_hash(a: [u64; 4]) -> HashOut<F> {
	HashOut {
		elements: [
			F::from_canonical_u64(a[0]),
			F::from_canonical_u64(a[1]),
			F::from_canonical_u64(a[2]),
			F::from_canonical_u64(a[3]),
		],
	}
}

/// Zero-allocation overwrite-mode `hash_no_pad` matching `PoseidonHash::hash_no_pad`.
#[inline]
pub fn hash_no_pad_1(inputs: &[F]) -> HashOut<F> {
	let mut state = [0u64; WIDTH];
	for chunk in inputs.chunks(RATE) {
		for (i, felt) in chunk.iter().enumerate() {
			state[i] = felt.to_canonical_u64();
		}
		permute_1(&mut state);
	}
	u64s_to_hash([
		gl_canonical(state[0]),
		gl_canonical(state[1]),
		gl_canonical(state[2]),
		gl_canonical(state[3]),
	])
}

/// Zero-allocation domain-separated `hash_leaf` matching `PoseidonHash::hash_leaf`.
#[inline]
pub fn hash_leaf_1(inputs: &[F]) -> [u64; 4] {
	let mut state = [0u64; WIDTH];
	state[RATE] = (inputs.len() + 1) as u64;
	for chunk in inputs.chunks(RATE) {
		for (i, felt) in chunk.iter().enumerate() {
			state[i] = felt.to_canonical_u64();
		}
		permute_1(&mut state);
	}
	[gl_canonical(state[0]), gl_canonical(state[1]), gl_canonical(state[2]), gl_canonical(state[3])]
}

/// Zero-allocation `two_to_one` matching `PoseidonHash::two_to_one` (`compress`).
#[inline(always)]
pub fn two_to_one_1(left: [u64; 4], right: [u64; 4]) -> [u64; 4] {
	let mut state = [0u64; WIDTH];
	state[0..4].copy_from_slice(&left);
	state[4..8].copy_from_slice(&right);
	permute_1(&mut state);
	[gl_canonical(state[0]), gl_canonical(state[1]), gl_canonical(state[2]), gl_canonical(state[3])]
}

/// 2-way lockstep `hash_leaf` for 2 base-field leaves of identical length.
#[inline]
pub fn hash_leaf_2(leaves: [&[F]; 2]) -> [[u64; 4]; 2] {
	let len = leaves[0].len();
	debug_assert_eq!(leaves[1].len(), len);
	let mut states = [[0u64; WIDTH]; 2];
	let cap = (len + 1) as u64;
	states[0][RATE] = cap;
	states[1][RATE] = cap;
	let mut off = 0;
	while off < len {
		let chunk_len = (len - off).min(RATE);
		for k in 0..2 {
			let slice = &leaves[k][off..off + chunk_len];
			for i in 0..chunk_len {
				states[k][i] = slice[i].to_canonical_u64();
			}
		}
		permute_2(&mut states);
		off += RATE;
	}
	core::array::from_fn(|k| {
		[
			gl_canonical(states[k][0]),
			gl_canonical(states[k][1]),
			gl_canonical(states[k][2]),
			gl_canonical(states[k][3]),
		]
	})
}

/// 2-way lockstep `hash_leaf` for 2 extension-field slices (zero allocation).
#[inline]
pub fn hash_ext_leaf_2(leaves: [&[Ext]; 2]) -> [[u64; 4]; 2] {
	let ext_len = leaves[0].len();
	debug_assert_eq!(leaves[1].len(), ext_len);
	let base_len = ext_len * D;
	let mut states = [[0u64; WIDTH]; 2];
	let cap = (base_len + 1) as u64;
	states[0][RATE] = cap;
	states[1][RATE] = cap;
	let mut off = 0;
	while off < ext_len {
		let chunk_ext = (ext_len - off).min(4);
		for k in 0..2 {
			let slice = &leaves[k][off..off + chunk_ext];
			for j in 0..chunk_ext {
				let arr = <Ext as FieldExtension<D>>::to_basefield_array(&slice[j]);
				states[k][2 * j] = arr[0].to_canonical_u64();
				states[k][2 * j + 1] = arr[1].to_canonical_u64();
			}
		}
		permute_2(&mut states);
		off += 4;
	}
	core::array::from_fn(|k| {
		[
			gl_canonical(states[k][0]),
			gl_canonical(states[k][1]),
			gl_canonical(states[k][2]),
			gl_canonical(states[k][3]),
		]
	})
}

/// 4-way lockstep `hash_leaf` for 4 base-field leaves of identical length.
#[inline]
pub fn hash_leaf_4(leaves: [&[F]; 4]) -> [[u64; 4]; 4] {
	let len = leaves[0].len();
	debug_assert!(leaves.iter().all(|l| l.len() == len));
	let mut states = [[0u64; WIDTH]; 4];
	let cap = (len + 1) as u64;
	for s in &mut states {
		s[RATE] = cap;
	}
	let mut off = 0;
	while off < len {
		let chunk_len = (len - off).min(RATE);
		for k in 0..4 {
			let slice = &leaves[k][off..off + chunk_len];
			for i in 0..chunk_len {
				states[k][i] = slice[i].to_canonical_u64();
			}
		}
		permute_4(&mut states);
		off += RATE;
	}
	core::array::from_fn(|k| {
		[
			gl_canonical(states[k][0]),
			gl_canonical(states[k][1]),
			gl_canonical(states[k][2]),
			gl_canonical(states[k][3]),
		]
	})
}

/// 4-way lockstep `hash_leaf` for 4 extension-field slices (flattened in place, zero allocation).
#[inline]
pub fn hash_ext_leaf_4(leaves: [&[Ext]; 4]) -> [[u64; 4]; 4] {
	let ext_len = leaves[0].len();
	debug_assert!(leaves.iter().all(|l| l.len() == ext_len));
	let base_len = ext_len * D;
	let mut states = [[0u64; WIDTH]; 4];
	let cap = (base_len + 1) as u64;
	for s in &mut states {
		s[RATE] = cap;
	}
	// RATE = 8 base felts = 4 extension elements per permutation.
	let mut off = 0;
	while off < ext_len {
		let chunk_ext = (ext_len - off).min(4);
		for k in 0..4 {
			let slice = &leaves[k][off..off + chunk_ext];
			for j in 0..chunk_ext {
				let arr = <Ext as FieldExtension<D>>::to_basefield_array(&slice[j]);
				states[k][2 * j] = arr[0].to_canonical_u64();
				states[k][2 * j + 1] = arr[1].to_canonical_u64();
			}
		}
		permute_4(&mut states);
		off += 4;
	}
	core::array::from_fn(|k| {
		[
			gl_canonical(states[k][0]),
			gl_canonical(states[k][1]),
			gl_canonical(states[k][2]),
			gl_canonical(states[k][3]),
		]
	})
}

/// 2-way lockstep `two_to_one` (`compress`).
#[inline(always)]
pub fn two_to_one_2(lefts: [[u64; 4]; 2], rights: [[u64; 4]; 2]) -> [[u64; 4]; 2] {
	let mut states = [[0u64; WIDTH]; 2];
	for k in 0..2 {
		states[k][0..4].copy_from_slice(&lefts[k]);
		states[k][4..8].copy_from_slice(&rights[k]);
	}
	permute_2(&mut states);
	core::array::from_fn(|k| {
		[
			gl_canonical(states[k][0]),
			gl_canonical(states[k][1]),
			gl_canonical(states[k][2]),
			gl_canonical(states[k][3]),
		]
	})
}

/// 4-way lockstep `two_to_one` (`compress`).
#[inline(always)]
pub fn two_to_one_4(lefts: [[u64; 4]; 4], rights: [[u64; 4]; 4]) -> [[u64; 4]; 4] {
	let mut states = [[0u64; WIDTH]; 4];
	for k in 0..4 {
		states[k][0..4].copy_from_slice(&lefts[k]);
		states[k][4..8].copy_from_slice(&rights[k]);
	}
	permute_4(&mut states);
	core::array::from_fn(|k| {
		[
			gl_canonical(states[k][0]),
			gl_canonical(states[k][1]),
			gl_canonical(states[k][2]),
			gl_canonical(states[k][3]),
		]
	})
}

/// Zero-allocation `hash_leaf` for a single extension-field slice.
#[inline]
pub fn hash_ext_leaf_1(evals: &[Ext]) -> [u64; 4] {
	let mut flat = [F::ZERO; 32];
	if evals.len() <= 16 {
		for (j, e) in evals.iter().enumerate() {
			let arr = <Ext as FieldExtension<D>>::to_basefield_array(e);
			flat[2 * j] = arr[0];
			flat[2 * j + 1] = arr[1];
		}
		hash_leaf_1(&flat[..evals.len() * 2])
	} else {
		let mut v = alloc::vec::Vec::with_capacity(evals.len() * 2);
		for e in evals {
			v.extend_from_slice(&<Ext as FieldExtension<D>>::to_basefield_array(e));
		}
		hash_leaf_1(&v)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use qp_plonky2_verifier::{
		plonk::config::{GenericConfig, Hasher},
		C,
	};

	#[test]
	fn poseidon1_matches_polygonzero_test_vectors() {
		let neg_one = P - 1;
		#[rustfmt::skip]
		let vectors: [([u64; WIDTH], [u64; WIDTH]); 4] = [
			([0; WIDTH],
			 [0x3c18a9786cb0b359, 0xc4055e3364a246c3, 0x7953db0ab48808f4, 0xc71603f33a1144ca,
			  0xd7709673896996dc, 0x46a84e87642f44ed, 0xd032648251ee0b3c, 0x1c687363b207df62,
			  0xdf8565563e8045fe, 0x40f5b37ff4254dae, 0xd070f637b431067c, 0x1792b1c4342109d7]),
			([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
			 [0xd64e1e3efc5b8e9e, 0x53666633020aaa47, 0xd40285597c6a8825, 0x613a4f81e81231d2,
			  0x414754bfebd051f0, 0xcb1f8980294a023f, 0x6eb2a9e4d54a9d0f, 0x1902bc3af467e056,
			  0xf045d5eafdc6021f, 0xe4150f77caaa3be5, 0xc9bfd01d39b50cce, 0x5c0a27fcb0e1459b]),
			([neg_one; WIDTH],
			 [0xbe0085cfc57a8357, 0xd95af71847d05c09, 0xcf55a13d33c1c953, 0x95803a74f4530e82,
			  0xfcd99eb30a135df1, 0xe095905e913a3029, 0xde0392461b42919b, 0x7d3260e24e81d031,
			  0x10d3d0465d9deaa0, 0xa87571083dfc2a47, 0xe18263681e9958f8, 0xe28e96f1ae5e60d3]),
			([0x8ccbbbea4fe5d2b7, 0xc2af59ee9ec49970, 0x90f7e1a9e658446a, 0xdcc0630a3ab8b1b8,
			  0x7ff8256bca20588c, 0x5d99a7ca0c44ecfb, 0x48452b17a70fbee3, 0xeb09d654690b6c88,
			  0x4a55d3a39c676a88, 0xc0407a38d2285139, 0xa234bac9356386d1, 0xe1633f2bad98a52f],
			 [0xa89280105650c4ec, 0xab542d53860d12ed, 0x5704148e9ccab94f, 0xd3a826d4b62da9f5,
			  0x8a7a6ca87892574f, 0xc7017e1cad1a674e, 0x1f06668922318e34, 0xa3b203bc8102676f,
			  0xfcc781b0ce382bf2, 0x934c69ff3ed14ba5, 0x504688a5996e8f13, 0x401f3f2ed524a2ba]),
		];

		// 1-way
		for &(input, expected) in &vectors {
			let mut s = input;
			permute_1(&mut s);
			assert_eq!(s.map(gl_canonical), expected, "permute_1 mismatch");
		}
		// 2-way
		for pair in vectors.chunks_exact(2) {
			let mut states = [pair[0].0, pair[1].0];
			permute_2(&mut states);
			assert_eq!(states[0].map(gl_canonical), pair[0].1, "permute_2[0] mismatch");
			assert_eq!(states[1].map(gl_canonical), pair[1].1, "permute_2[1] mismatch");
		}
		// 4-way
		let mut states4 = [vectors[0].0, vectors[1].0, vectors[2].0, vectors[3].0];
		permute_4(&mut states4);
		for k in 0..4 {
			assert_eq!(states4[k].map(gl_canonical), vectors[k].1, "permute_4[{k}] mismatch");
		}
		#[cfg(target_arch = "x86_64")]
		if std::arch::is_x86_feature_detected!("avx2") {
			let mut avx_states = [vectors[0].0, vectors[1].0, vectors[2].0, vectors[3].0];
			// SAFETY: `is_x86_feature_detected!("avx2")` checked above.
			unsafe {
				avx2_poseidon::permute_4_avx2(&mut avx_states);
			}
			for k in 0..4 {
				assert_eq!(
					avx_states[k].map(gl_canonical),
					vectors[k].1,
					"permute_4_avx2[{k}] mismatch"
				);
			}
		}
	}

	#[test]
	fn poseidon1_sponge_helpers_match_reference_hasher() {
		let inputs: alloc::vec::Vec<F> = (0..41u64)
			.map(|i| F::from_canonical_u64(i.wrapping_mul(0x9E37_79B9_7F4A_7C15) % P))
			.collect();
		for len in [0usize, 1, 7, 8, 9, 16, 25, 41] {
			let sl = &inputs[..len];
			assert_eq!(hash_no_pad_1(sl), <C as GenericConfig<D>>::Hasher::hash_no_pad(sl));
			assert_eq!(
				u64s_to_hash(hash_leaf_1(sl)),
				<C as GenericConfig<D>>::Hasher::hash_leaf(sl)
			);
		}
		let l2 = [&inputs[0..19], &inputs[7..26]];
		let h2 = hash_leaf_2(l2);
		for k in 0..2 {
			assert_eq!(u64s_to_hash(h2[k]), <C as GenericConfig<D>>::Hasher::hash_leaf(l2[k]));
		}
		let l4 = [&inputs[0..19], &inputs[3..22], &inputs[7..26], &inputs[11..30]];
		let h4 = hash_leaf_4(l4);
		for k in 0..4 {
			assert_eq!(u64s_to_hash(h4[k]), <C as GenericConfig<D>>::Hasher::hash_leaf(l4[k]));
		}
	}

	#[test]
	fn reduce128_edge_cases_match_u128_modulo() {
		let edges: [u128; 10] = [
			0,
			1,
			P as u128 - 1,
			P as u128,
			P as u128 + 1,
			u64::MAX as u128,
			(u64::MAX as u128) * (u64::MAX as u128),
			(P as u128 - 1) * (P as u128 - 1),
			u128::MAX - 1,
			u128::MAX,
		];
		for x in edges {
			let got = gl_canonical(reduce128(x));
			let expected = (x % (P as u128)) as u64;
			assert_eq!(got, expected, "reduce128 mismatch on x={x:#x}");
		}
	}
}
