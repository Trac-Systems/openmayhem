import b4a from 'b4a';

// Original bytes from the signed mainnet Hyperbee. Expected fields were decoded with protobufjs 7.6.5.
// View key 7159a99655b27393846c59129120afbaf0c6de1ae392d8bf127b587ea9ed6cc5.
export default [
    {
        name: 'TRANSFER at view sequence 34',
        wire:
            'CA0SP3RyYWMxbXZ1NWFyMjJtZWo3ZWw5OTV0dWd5eW54ZnRoZHdoOTVwdWtscTAwcnJqcmhqOWh4cTJhc3o0ZHg5MzKgAwog' +
            'R1NVuTbeL7z46qbdtSSk35Cqj+ui+jBxgSmdykZpHugSINT+Kf/VY8ukwXJvT0yOAPNnIJt6P05sIMMQgEHv5p5MGj90cmFj' +
            'MWF4eDIzdmpjc2NmdGgzMGQwdDU5N2V5bGtxZWRkYTg1eHlsM3NoNHpnamxnYTJmbnprN3FxZm1uZmoiEAAAAAAAAAAADeC2' +
            's6dkAAAqIGyJzeEtlq7WPvSO9ufVLlhbBEaM2a6GRiNAuRvEskEzMkCucZ6Ed7JJAIUUuWF1KPlk+rOvdFKHTYvko9ZFxl3z' +
            'TS/4qL2t9n+KPP1tYUD/7e6y46QqtvbvIfzdeDHlY1ENOj90cmFjMWh5ZzNtdjU3ZnBoMzVxZXY0eHNhNzRuN3JleTJsa2c5' +
            'cHVxOXl6cTZhcTg0cjAyM2xkY3F5azg4OXpCIEwbcH5sLgLRAB13wXV0FQB0lenaC7yFtm/GkLw95lTXSkDQS/JVbD9atkyL' +
            'LZdHpPXgSayDmAdZm2e6jKzqL9P0H0XScGYGwTFXpKP4ap5N8k1y4m5DzFvHBXiPzYbXKqcF',
        expected: {
            type: 13,
            address: b4a.from('trac1mvu5ar22mej7el995tugyynxfthdwh95puklq00rrjrhj9hxq2asz4dx93'),
            tro: {
                tx: b4a.from('475355b936de2fbcf8eaa6ddb524a4df90aa8feba2fa307181299dca46691ee8', 'hex'),
                txv: b4a.from('d4fe29ffd563cba4c1726f4f4c8e00f367209b7a3f4e6c20c3108041efe69e4c', 'hex'),
                to: b4a.from('trac1axx23vjcscfth30d0t597eylkqedda85xyl3sh4zgjlga2fnzk7qqfmnfj'),
                am: b4a.from('00000000000000000de0b6b3a7640000', 'hex'),
                in: b4a.from('6c89cde12d96aed63ef48ef6e7d52e585b04468cd9ae86462340b91bc4b24133', 'hex'),
                is: b4a.from('ae719e8477b249008514b9617528f964fab3af7452874d8be4a3d645c65df34d2ff8a8bdadf67f8a3cfd6d6140ffedeeb2e3a42ab6f6ef21fcdd7831e563510d', 'hex'),
                va: b4a.from('trac1hyg3mv57fph35qev4xsa74n7rey2lkg9puq9yzq6aq84r023ldcqyk889z'),
                vn: b4a.from('4c1b707e6c2e02d1001d77c1757415007495e9da0bbc85b66fc690bc3de654d7', 'hex'),
                vs: b4a.from('d04bf2556c3f5ab64c8b2d9747a4f5e049ac839807599b67ba8cacea2fd3f41f45d2706606c13157a4a3f86a9e4df24d72e26e43cc5bc705788fcd86d72aa705', 'hex')
            }
        }
    },
    {
        name: 'TX at view sequence 50487',
        wire:
            'CAwSP3RyYWMxNGw5anhydHA2MGx5bTR5czhmdnR1bWZ2aDZ2aGgyaHFsemY1ZnM3MmV6NHV4dHp4cGY1cXpjOGw2Y0rVAwog' +
            'ohWUTZEbpkyQv9kdX7VmuPP/DjhGwENa67oyeDmSqcISIFT1fI08T7PmUyAaqaBA4/Zz6AyTmpXwpHexj+Udv9GGGiCwFOgi' +
            '6+qpumLFrmbZf3OzuLVgEQpBye6ACqeFFVykQCIgc5gt4/XA9wzkj5kg/qdnQNG1BCwFO67AumDEc9O0aJgqILAU6CLr6qm6' +
            'YsWuZtl/c7O4tWARCkHJ7oAKp4UVXKRAMiCsvDpDRNOoBBAdQOU9sd2oK3Z2RkJa9zWZ1M1ld9aWhTogdHISMm1lxgt9PFyo' +
            'iJHwLwjVX8epHJqSrbuadqtN17BCQAfmtekWVYmmwfoENvP3ukAg99vsnUoBq7hEL5PPFMbR9dwqRu8ttAk2MUNtmPHSpfYh' +
            'Y0G7ctWncPH05xlEVgNKP3RyYWMxbHQ5Nmdqd2twMmg4cDhrZDh4azgwOWhrdjN0aDNwYTBucXd0cnR4a3Fxc2t3NTl5cmdt' +
            'cThwOGdzN1Ig+NwPIXYG+o5VDUiNeWhuVjzpkfTjWEwIWlNxsja23odaQCwKnI+AoRQ0+gYSRaSN6cgfCdnwuESrIcY7UUuA' +
            'gwpcPJIrCQ8PpzSN27kf0m44B004o7beopUgwiPLnK2P2QM=',
        expected: {
            type: 12,
            address: b4a.from('trac14l9jxrtp60lym4ys8fvtumfvh6vhh2hqlzf5fs72ez4uxtzxpf5qzc8l6c'),
            txo: {
                tx: b4a.from('a215944d911ba64c90bfd91d5fb566b8f3ff0e3846c0435aebba32783992a9c2', 'hex'),
                txv: b4a.from('54f57c8d3c4fb3e653201aa9a040e3f673e80c939a95f0a477b18fe51dbfd186', 'hex'),
                iw: b4a.from('b014e822ebeaa9ba62c5ae66d97f73b3b8b560110a41c9ee800aa785155ca440', 'hex'),
                ch: b4a.from('73982de3f5c0f70ce48f9920fea76740d1b5042c053baec0ba60c473d3b46898', 'hex'),
                bs: b4a.from('b014e822ebeaa9ba62c5ae66d97f73b3b8b560110a41c9ee800aa785155ca440', 'hex'),
                mbs: b4a.from('acbc3a4344d3a804101d40e53db1dda82b767646425af73599d4cd6577d69685', 'hex'),
                in: b4a.from('747212326d65c60b7d3c5ca88891f02f08d55fc7a91c9a92adbb9a76ab4dd7b0', 'hex'),
                is: b4a.from('07e6b5e9165589a6c1fa0436f3f7ba4020f7dbec9d4a01abb8442f93cf14c6d1f5dc2a46ef2db4093631436d98f1d2a5f6216341bb72d5a770f1f4e719445603', 'hex'),
                va: b4a.from('trac1lt96gjwkp2h8p8kd8xk809hkv3th3pa0nqwtrtxkqqskw59yrgmq8p8gs7'),
                vn: b4a.from('f8dc0f217606fa8e550d488d79686e563ce991f4e3584c085a5371b236b6de87', 'hex'),
                vs: b4a.from('2c0a9c8f80a11434fa061245a48de9c81f09d9f0b844ab21c63b514b80830a5c3c922b090f0fa7348ddbb91fd26e38074d38a3b6dea29520c223cb9cad8fd903', 'hex')
            }
        }
    }
];
