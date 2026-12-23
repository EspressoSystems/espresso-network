//! Crafted Ed448 inputs on which two verifiers that both follow RFC 8032 can disagree, each
//! with the verdict of OpenSSL.
//!
//! An independent Python implementation of the RFC 8032 arithmetic made them, in projective
//! coordinates on edwards448, outside this crate and outside both backends. Each is a signature
//! that the owner of a key can make: torsion in R or in the key, R equal to each point of small
//! order, non-canonical encodings, set bits in byte 56, and S not below L. Small-order points: the
//! identity, the point of order 2 (x = 0, y = -1) and the two of order 4 (x = 1 or -1, y = 0). The
//! verdicts are those of OpenSSL 3.5.9 and 3.6.3, whose Ed448 code is the same; the tests check them
//! against the OpenSSL this crate links.

pub(super) struct Crafted {
    pub case: &'static str,
    pub key: &'static str,
    pub message: &'static str,
    pub signature: &'static str,
    pub valid: bool,
}

pub(super) const CRAFTED: &[Crafted] = &[
    Crafted {
        case: "honest signature: k0 m0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "",
        signature: concat!(
            "ce6ab231690d322c4b4f5249765090bcea87613b7e98c8e22ff868dae0a6141e8a8e59de31db",
            "6672f891129f483d8fae3e12e015e36d283580a529127d375a3788843126e3e8d666a2e79ea1",
            "0c7ae910776e8be9f1c1241c0a70588cffc9610272fc0488c5c877b97c9e51b0ed0d73391200",
        ),
        valid: true,
    },
    Crafted {
        case: "honest signature: k1 m3",
        key: concat!(
            "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7",
            "f7e9da16e1cde9301b29f48128b3cbd1168580",
        ),
        message: concat!(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425",
            "262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b",
            "4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f7071",
            "72737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f9091929394959697",
            "98999a9b9c9d9e9fa0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbd",
            "bebfc0c1c2c3c4c5c6c7",
        ),
        signature: concat!(
            "c1f1f75ed8013b5bddda0686f080ff8853e56ddc32177e12a2f704ebece923ca7527849d6cb5",
            "81f6152da5a28fc6dfeb4ec26e3d448beb0500833f3272c8dc2df4c0f6a158ffae8f96982553",
            "f4a9fd95d126bf430a271eec48b36e98c9ae4977e06a9acf51fc5b27f0c4918a537feba82a00",
        ),
        valid: true,
    },
    Crafted {
        case: "R plus a point of small order, S honest for that R: R+T2 k0 m1",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "61",
        signature: concat!(
            "99a63ddbcf390c5a9d0aa756425b218b721a129a56223dc1af54fde2763bf31ea6f3820daf0b",
            "3dff3f7670741495e2a3c0d4f3988677f595004ef15ffd038da7dc0ce0184de0fc0872ad002d",
            "67c394a347082dac4c876a51a6beb09e4a28d0bfa7dd8f5a4856354715ea857705ffa74c1e00",
        ),
        valid: true,
    },
    Crafted {
        case: "R plus a point of small order, S honest for that R: R+T4 k1 m1",
        key: concat!(
            "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7",
            "f7e9da16e1cde9301b29f48128b3cbd1168580",
        ),
        message: "61",
        signature: concat!(
            "2beb466ac537b11ec856846f96fdb1cd983363f32fb6261fe86ea39c7470d22d0e589199ad56",
            "643727e96c8c096bac93e518709853039864804a53d5bbf5b39d74e928ba67df5873949c3ce5",
            "643367219ead5e8b3b47ec3f17cf885dd4c1a70359549543edf00fa51dc9b4e11b933d140200",
        ),
        valid: true,
    },
    Crafted {
        case: "R plus a point of small order, S honest for that R: R+T4n k2 m1",
        key: concat!(
            "b52fd5b2cb34d6f944ab81d765fa026b63fd8448b4890d025cba17308a312ae4f31a012dc08c",
            "891e9a7c3d29dbad1aaf964e6c74073249f300",
        ),
        message: "61",
        signature: concat!(
            "da8e8ab84a6c3dd0cec03cc48c91bd54f9911dcaa4d30b0c5ccb78f3042536848325fd54e338",
            "8eae201e4b4ee150288938eab34088f3f2e5801d929776aba80cd64b5fdd7775fc18a15e603c",
            "468989f1e3fbc8cabd5d0f53cdbe602cf324b6e1ceb5d05c47427116b79eaa3a385c9fd12d00",
        ),
        valid: true,
    },
    Crafted {
        case: "R is a point of small order (nonce 0): R=identity k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "0100000000000000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000000000000000008c9156a0860d4915fdb75ed23f182d3f14b0f2",
            "8002e70e13057d066d2e5f0747908171c85b3503b25477092f66eb8692ec62bcfdb991b90400",
        ),
        valid: false,
    },
    Crafted {
        case: "R is a point of small order (nonce 0): R=T2 k1",
        key: concat!(
            "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7",
            "f7e9da16e1cde9301b29f48128b3cbd1168580",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "fefffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff0078613415d849c289743593eae9b436186cc804",
            "89d116ac8c181f706295610164824c9875c896b27bbe549bd6dc476f5d575403e53e4f402600",
        ),
        valid: false,
    },
    Crafted {
        case: "R is a point of small order (nonce 0): R=T4 k2",
        key: concat!(
            "b52fd5b2cb34d6f944ab81d765fa026b63fd8448b4890d025cba17308a312ae4f31a012dc08c",
            "891e9a7c3d29dbad1aaf964e6c74073249f300",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000008072c03f32f8999cec01134e27c2d6c04d5a8d66",
            "58b48e962f412d55f163defa7d66b97cb269aec0585083c6b0ff9a4b14b33cf43afcc5a20800",
        ),
        valid: true,
    },
    Crafted {
        case: "R is a point of small order (nonce 0): R=T4n k3",
        key: concat!(
            "18e2f925aef56fc05910474593ee84c932bc7ea4d352a3416f72d115e60eb58cd862f73ac508",
            "86fbaad6354a4eeb01fd9f740491fb11f59580",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000000469ca6f90df7497eae55df2f9065031aa56443",
            "0ac091208cf0cb6ff616adba904beb3afa9214e8d043c82c31e0d19b6acc58867d1e271d0e00",
        ),
        valid: true,
    },
    Crafted {
        case: "key with a part of small order, honest signing: A+T2 k0 m0",
        key: concat!(
            "a4c501fc7875b64d7dcd2b0e5bbd51421ef607f85310820265809a469c01ad29ab8ced353130",
            "0fbcc8af7062dad6570e996e964de3cd3b7f80",
        ),
        message: "6b6579207769746820746f7273696f6e2030",
        signature: concat!(
            "b8def9b60bbf724367ce2f45ef1c491014831a3981d125e2eaea9707a83b2b6b34da909b1f5a",
            "a0d52a9f52bead7c182cdcee4633612d5492805370bb7dcc693adb8760fa83ec2f58049f6745",
            "907badaf7227cc5f9369f3e96a1da6bceda0f937e7da039b38a0b5bb8fc10f3cc5e8be583700",
        ),
        valid: true,
    },
    Crafted {
        case: "key with a part of small order, honest signing: A+T4 k0 m1",
        key: concat!(
            "6d7c580b8473fc7e59267588911dfc858be3ca75765f32e26f55e2c5bd36a2756589c68f624d",
            "4fa6c76d118bb5cbd99962090deba2e3dbff80",
        ),
        message: "6b6579207769746820746f7273696f6e2031",
        signature: concat!(
            "71306cd89f127a45827848ca918d85a5349cd3765273e222e77a2f7e809a256dc09f5cf5e114",
            "e9451e288e82561e190206aa4206e333c4390002be2de58312a7fe2d71f0b9936671f1e2394b",
            "b758e1dd28f8139152017cffa09736b528f80ba3e903c15c6d40fedc6a0b50e152e6adb43d00",
        ),
        valid: true,
    },
    Crafted {
        case: "key with a part of small order, honest signing: A+T4n k1 m2",
        key: concat!(
            "95cd4460a45d4787447193d5c538cb8bec3a86ae1abaf924a84b2520474ca16ce0338daada54",
            "1a57568622c7bf24747cedd36aad08b77ed880",
        ),
        message: "6b6579207769746820746f7273696f6e2032",
        signature: concat!(
            "a29a2a4bd6f5ce3c993518acc6a0e4b92208bbdb48aca79d475e86f26248b95680befa95fa93",
            "016f241ea984035b5fde636b7fd87e771011003e02bf31c253b7c51d4bdb8a6b18ecffc19e2d",
            "6708ad4b8d021d122e878ebfe618e7f2e8fd05f8b9b8263fb27b0f97171b79dd8cadd0243b00",
        ),
        valid: true,
    },
    Crafted {
        case: "key and R with parts of small order: A+T4 R+T2 m0",
        key: concat!(
            "6d7c580b8473fc7e59267588911dfc858be3ca75765f32e26f55e2c5bd36a2756589c68f624d",
            "4fa6c76d118bb5cbd99962090deba2e3dbff80",
        ),
        message: "626f74682030",
        signature: concat!(
            "1d936ba2f5514012d04d0020dcb3f63dc390a75c917be4bd281b7ba244ccadfc990da6c2a5e0",
            "17ab18ceecc0513d5a2c40ef8134e69bf72e007e5f84591bb12a21481296b62f928f17e0b25e",
            "8b3eab49159c7ff2524668de0ad42880e77f84c5e45c990da87a9c1a673516661088a3322200",
        ),
        valid: true,
    },
    Crafted {
        case: "key and R with parts of small order: A+T2 R+T4n m1",
        key: concat!(
            "a4c501fc7875b64d7dcd2b0e5bbd51421ef607f85310820265809a469c01ad29ab8ced353130",
            "0fbcc8af7062dad6570e996e964de3cd3b7f80",
        ),
        message: "626f74682031",
        signature: concat!(
            "ddd330d247ac5196e67710f6fa91b74464f35cf852e2d42f5313110fff08e776128eb23a6127",
            "088d65b4b8509dce091a2bba1a0cbe3d82d000ad4ef0207dc5c936f46d35eee46e6f22831022",
            "ccc58d70d7bf3fc1b9132c1bfd1860cc140a04d70d7a150c835f118eeb68e1fddc22c34d0600",
        ),
        valid: true,
    },
    Crafted {
        case: "S not below L: S+1L k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "61",
        signature: concat!(
            "6659c22430c6f3a562f558a9bda4de748de5ed65a9ddc23e50ab021d88c40ce1590c7df250f4",
            "c200c0898f8beb6a1d5c3f2b0c6779880a6a8047e5d7fec456ba246ef8fbb25b8045206e686b",
            "59bb5ff661133975a8ccd7c5a0ee5384400bf3f3fb58ce7185d591fc1c674d7455b9d3844500",
        ),
        valid: false,
    },
    Crafted {
        case: "S not below L: S+2L k1",
        key: concat!(
            "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7",
            "f7e9da16e1cde9301b29f48128b3cbd1168580",
        ),
        message: "61",
        signature: concat!(
            "dff288b221bda81e8bd8bcf40ad1b0d2bcbd38d9ef4e322424b029d197d5650f341d9e7c4ef1",
            "2e738382119661cd59ef1c4d90e7a4f9d73100956d18fc5534928908ae4ea5fcc3f03cb85673",
            "a81fc9689089ee4fdce04a7562b103e8f777e03cf16bb1515ca6855985d93f0a6fbc3b559200",
        ),
        valid: false,
    },
    Crafted {
        case: "S not below L: S+3L k2",
        key: concat!(
            "b52fd5b2cb34d6f944ab81d765fa026b63fd8448b4890d025cba17308a312ae4f31a012dc08c",
            "891e9a7c3d29dbad1aaf964e6c74073249f300",
        ),
        message: "61",
        signature: concat!(
            "002cff59946a8c06cd4a0d61e04009a80fe7e071f5805c8b58bcf604c80cbd2873eb9a1e4a53",
            "3bd525227b2bc99dfd559f59c37e38d3b3320047f7dcfdd2669e4aee2fc4fb9d171a468572da",
            "a9c099ee897d1687f2d68de2f3aa244544fbe1c1f0e420aab24743c6de6af6465ad55afee400",
        ),
        valid: false,
    },
    Crafted {
        case: "S not below L: S+2^448 k3",
        key: concat!(
            "18e2f925aef56fc05910474593ee84c932bc7ea4d352a3416f72d115e60eb58cd862f73ac508",
            "86fbaad6354a4eeb01fd9f740491fb11f59580",
        ),
        message: "61",
        signature: concat!(
            "90a28b7147821113c7ab9fd2cee1a2feff34724c40fd7141e4cff53d48ccb4419ed0ff237291",
            "2ca67ec92171126e8d9182b7a0ece9f68c060008340bc8f2801e61b57bb4fbaf596860819913",
            "cb81a87afdb0afc4a16ca9d5400813e4358907ae9c277a8cc52860e7f6a91c5080e5924e1001",
        ),
        valid: false,
    },
    Crafted {
        case: "R with low bits of byte 56 set, signed over those bytes: R byte56|=0x1 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "627974652035362030",
        signature: concat!(
            "426b164925c70045f424060851ede8de3dc7b5877b5e7c6d08637f95e5977b0deab6577bd4d0",
            "10a76297c3eda26c460ca83790c658a709b501418641ae51445ed5354e87465da3b548012bc8",
            "c60517d465a23e74531653465a22493fcea90be798201839ac27349792fae75b9d4db4972a00",
        ),
        valid: false,
    },
    Crafted {
        case: "R with low bits of byte 56 set, signed over those bytes: R byte56|=0x7f k1",
        key: concat!(
            "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7",
            "f7e9da16e1cde9301b29f48128b3cbd1168580",
        ),
        message: "627974652035362032",
        signature: concat!(
            "a9d8bc388b8cd1a90fdb21ac5b17d3b83e66b581ebf716c51c41d3820e3ada3ec4b9c27f776a",
            "008f4368f139b443e1274104d42b7cde7890ff3e7957093926b956d87f8dfd27638c3cfa1cab",
            "ac6980669a501504e9689aed65fd1a77cf86f0f6b480f23d22db075afda898520bb3963b3e00",
        ),
        valid: false,
    },
    Crafted {
        case: "key with low bits of byte 56 set, signed over those bytes: A byte56|=0x1 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48001",
        ),
        message: "627974652035362030",
        signature: concat!(
            "426b164925c70045f424060851ede8de3dc7b5877b5e7c6d08637f95e5977b0deab6577bd4d0",
            "10a76297c3eda26c460ca83790c658a709b5009cc8941133c373f90ed2d1685bac639c04e3d5",
            "45559ac115f72f828d24640d288a697aa9d6b59ee6426fbfed4db61b438a7314baabbbd72200",
        ),
        valid: false,
    },
    Crafted {
        case: "key with low bits of byte 56 set, signed over those bytes: A byte56|=0x40 k1",
        key: concat!(
            "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7",
            "f7e9da16e1cde9301b29f48128b3cbd11685c0",
        ),
        message: "627974652035362031",
        signature: concat!(
            "d65b8a83f176b139bcb01e9c2af7b72190777c0ea250a541ae0a937399d7cf1cfb6e4214d339",
            "9aac423ca2e269029656c9b8cc14b90cd55700f8ce7658d3317dc1c460b701764c2c0b5db2ba",
            "7067dd0d6a270733c36858bda8e89b5db160156de8230ca72c13064b1ee8dd375670b2e00c00",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R T4 as y=p, sign 1 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff809fbbe05b793396d3377c623294bbca904f494b",
            "df368878962b8e12b64cd3f2d2af30e79844b8fce422912c5bda42f8626e4d894aa1d3731d00",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R T4n as y=p, sign 0 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff00146cc2ba301d1ea349803ec18682a53eff68a7",
            "5d015e3307e8f656f786e81632af44b06429edeadf718a6877f56d38b819027cc47bc4822500",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R identity as y=p+1 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "00000000000000000000000000000000000000000000000000000000ffffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff008d3a9e27e8367050757364175eea89717503e5",
            "36b566d1951a8c03a1550e709557a377db4ccb67a8c76a69f86b422562a9e55af01a25401600",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R identity as y=p+1, sign 1 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "00000000000000000000000000000000000000000000000000000000ffffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff80da313c8f5715eb87d9d18d694bb19b11ff85a8",
            "8e331e30371a0f04096c6e3c528aee5c294aa81f8c9254a438122086ae44b29b1547b4ed3900",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R identity, negative zero k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "0100000000000000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000000000000000801ada3c927b9e6c6c4f486aaff13174021e5c47",
            "4128c63b693960a7b08020b6970c285c57da8fe5030d58a0a90cd65c196bffa5debe3ccc3d00",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R T2, negative zero k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "fefffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff803c653408342fd947a028db74a393c218524673",
            "0aff89144efc241e733399abf80ad8ac8d7924d3e58bee5c1ce4857cfa5327abf772d01c0300",
        ),
        valid: false,
    },
    Crafted {
        case: "R a non-canonical encoding of a small-order point: R T4 as y=2^448 k0",
        key: concat!(
            "5b3afe03878a49b28232d4f1a442aebde109f807acef7dfd9a7f65b962fe52d6547312cacecf",
            "f04337508f9d2529a8f1669169b21c32c48000",
        ),
        message: "636f6e73656e73757320766f7465",
        signature: concat!(
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000000000000000814b44e1eb5a47695ed40e46009d8c0a26a017d3",
            "dee87b2372d14f780d2d49e58ab40eccbaa8ce64f1ffb468f2f41ef498f88dcbfd1ace583400",
        ),
        valid: false,
    },
    Crafted {
        case: "key of small order, the forgery R = B, S = 1: A=identity canonical m1",
        key: concat!(
            "0100000000000000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000000",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key of small order, the forgery R = B, S = 1: A=T2 canonical m1",
        key: concat!(
            "fefffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff00",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key of small order, the forgery R = B, S = 1: A=T4 canonical m1",
        key: concat!(
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000080",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: true,
    },
    Crafted {
        case: "key of small order, the forgery R = B, S = 1: A=T4n canonical m1",
        key: concat!(
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000000",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: true,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               T4 as y=p, sign 1 m1",
        key: concat!(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff80",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               T4n as y=p, sign 0 m1",
        key: concat!(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff00",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               identity as y=p+1 m1",
        key: concat!(
            "00000000000000000000000000000000000000000000000000000000ffffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff00",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               identity as y=p+1, sign 1 m1",
        key: concat!(
            "00000000000000000000000000000000000000000000000000000000ffffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff80",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               identity, negative zero m1",
        key: concat!(
            "0100000000000000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000080",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               T2, negative zero m1",
        key: concat!(
            "fefffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffff",
            "ffffffffffffffffffffffffffffffffffff80",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
    Crafted {
        case: "key a non-canonical encoding of a small-order point, the forgery R = B, S = 1: A \
               T4 as y=2^448 m1",
        key: concat!(
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000081",
        ),
        message: "61",
        signature: concat!(
            "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373",
            "ea4b62c7c9563720768824bcb66e71463f690001000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
        valid: false,
    },
];
