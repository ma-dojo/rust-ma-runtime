# ma-runtime – Yorùbá
lang-name = Yorùbá

own-did-published = Àkọsílẹ̀ DID ti ara mi ti jẹ̀ tẹ̀jáde sí IPNS
own-did-publish-failed = Títẹ̀jáde àkọsílẹ̀ DID ti ara mi kùnà
own-did-publish-timeout = Títẹ̀jáde àkọsílẹ̀ DID ti ara mi gba àkókò ju ìdá 2 lọ
started = ma runtime ti bẹ̀rẹ̀
shutdown-requested = A ti béèrè ìpadasẹ̀yìn
closing-endpoint = Ó ń pa iroh endpoint...
shutdown-complete = Ìpadasẹ̀yìn ti parí
status-listening = Sèébà ipo ń gbọ́
ipfs-message-rejected = Ìfiránṣẹ́ IPFS ti kọ̀
ctrlc-handler-failed = Olùdarí Ctrl-C ti kùnà
node-connected = Eku-opo ti so mọ́ ìlànà
received-encrypted-ma-msg = Ìfiránṣẹ́ ma tí wọn sọ ní àṣírí ti wọlé ní /ma/ipfs/0.0.1
ping-received = :ping ti wọlé, ń rán :pong
did-publish-request-received = Ìbéèrè títẹ̀jáde àkọsílẹ̀ DID ti wọlé
document-published = Àkọsílẹ̀ ti tẹ̀jáde
did-publish-cid-reply-sent = Ìdáhùn CID fún títẹ̀jáde DID ti rán
did-publish-resolve-failed = Kùnà láti yanjú olùrán fún ìfíjísọ̀ ìdáhùn ipfs-publish
ipfs-store-request-received = Ìbéèrè àpamọ́ IPFS ti wọlé
ipfs-stored = Àkóónú ti fi pamọ́ sí IPFS
ipfs-store-cid-reply-sent = Ìdáhùn CID ti rán
ipfs-store-resolve-failed = Kùnà láti yanjú olùrán fún ìfíjísọ̀ ìdáhùn ipfs-store

# Ìránṣẹ́ ẹ̀dá
bootstrap-complete = Bootstrap ti parí
entity-loaded = Ẹ̀rọ ẹ̀dá ti kojọpọ
entity-load-failed = Kùnà láti kojọpọ ẹ̀rọ ẹ̀dá
root-list-entities = #root: àkójọ ẹ̀dá
entity-created = Ẹ̀dá ti ṣẹ̀dá
entity-reloaded = Ẹ̀rọ ẹ̀dá ti tún kojọpọ
entity-deleted = Ẹ̀dá ti paarẹ́
entity-states-saving = Ó ń fi ipò ẹ̀dá pamọ́ sí IPFS
entity-state-saving = Ó ń fi ipò ẹ̀dá pamọ́
entity-state-saved = Ipò ẹ̀dá ti fi pamọ́
entity-state-empty = Ẹ̀rọ dápadà ipò òfìfo, ìpamọ́ fo
entity-states-saved = Ipò ẹ̀dá ti fi pamọ́

# Ìbẹ̀rẹ̀ àkọ́kọ́ / ìbẹ̀rẹ̀ àdáṣe

# Ìní
runtime-claimed = Runtime ti forúkọsilẹ̀.

# Àwọn ẹ̀dá ìpìlẹ̀ tí a dáàbò bò
refuse-delete-root = Mo kọ̀ pátápátá láti pa ẹ̀dá ìpìlẹ̀ tí a nílò rẹ́
runtime-claim-persisted = Onígbọwọ ti kọ sí ìtọ́nisọ̀.


# Namespace creation (:create)
crud-message-received = A gba ifiranṣẹ CRUD
crud-acl-updated = ACL ọna gbigbe gbongbon ti ni imudojuiwọn

# CRUD validation errors
cidv1-required = iye gbọdọ jẹ CIDv1 bere (bẹrẹ pẹlu 'b'; CIDv0 'Qm…' ko gba)
config-key-protected = bọtini config '%key%' ni aabo
config-key-no-delete = bọtini config '%key%' ti daemon ko le parẹ
config-key-not-manifest = bọtini config '%key%' kii ṣe bọtini manifest config ti a mọ
wrong-crud-protocol = ilana CRUD ti ko tọ: %type%
entity-name-invalid = orúkọ entity gbọdọ jẹ UTF-8 tí a lè tẹ
reserved-entity-name = orúkọ entity '%name%' jẹ ìpamọ́genesis-kind-owner-only = Onígọ̀wọ́ runtime nìkan ló lè ṣẹ̀dá entity onírúurun genesis
# IPv6 config
ipv6-enabled = IPv6 ti ṣiṣẹ — n so IPv4 àti IPv6 papọ̀
ipv6-disabled = A ti pa IPv6 — IPv4 nikan ni a n sopọ (restart nilo lati mu pada wọle)
ipv6-enable-restart-required = Ti fi pamọ. Restart nilo lati fi iyipada yii sinu ẹrọ.
ipv6-enable-unchanged = ipv6_enable ti tẹlẹ ṣeto si iye yẹn — ko si iyipada.

entity-reload-skipped = Atunbere entity ti fo nitori ilẹkun atunbere ti wa ni pipade
entity-reload-started = Atunbere entity ti bẹrẹ
entity-reload-kind-lookup-failed = Ko le gba manifest fun wiwa kind lakoko atunbere entity
entity-reload-kind-missing = Kind ko si ninu manifest; ko le tun entity gba
entity-reload-kind-fetch-failed = Ko le gba kind node lakoko atunbere entity
entity-reload-kind-extends-failed = Ko le yanjú ẹwọn extends kind lakoko atunbere entity
entity-reload-manifest-state-update-failed = Ko le ṣe imudojuiwọn manifest pẹlu ipo lọwọlọwọ ṣaaju atunbere; n ṣetọju plugin lọwọlọwọ
entity-reload-state-persist-failed = Ko le fipamọ ipo lọwọlọwọ ṣaaju atunbere; n ṣetọju plugin lọwọlọwọ
entity-reload-current-node-load-failed = Ko le gba entity node lọwọlọwọ ṣaaju atunbere; n ṣetọju plugin lọwọlọwọ
entity-reload-failed = Entity ti kuna atunbere; n yọ kuro titi di atunbere to n bọ
entity-reload-state-produced-failed = Ko le fipamọ ipo ti ṣelọpọ lakoko atunbere
entity-reloaded-manifest-updated = Entity ti tun gba ti ṣe imudojuiwọn ninu manifest
entity-reloaded-manifest-update-failed = Ko le ṣe imudojuiwọn entity ti tun gba ninu manifest
bootstrap-remote-root-pin-misconfigured = Remote root pinning ti ṣeto ni aṣiṣe
bootstrap-remote-root-pin-confirmed = Remote root pin ti jẹrisi
bootstrap-kinds-tree-published = Igi kinds runtime ti tẹjade
bootstrap-kinds-overlay-pin-update-failed = Pin/update ti kuna lẹhin kinds overlay
bootstrap-kinds-overlay-published = Runtime manifest ti tẹjade lẹhin kinds overlay
bootstrap-runtime-manifest-published = Runtime root manifest ti tẹjade
bootstrap-root-pin-replacement-failed = N tẹsiwaju lẹhin ikuna rirọpo remote root pin
bootstrap-root-pin-update-failed = Pin/update ti kuna lẹhin bootstrap
bootstrap-kind-published = Kind node ti tẹjade
bootstrap-entity-registering-prepublished = N ṣe forukọsilẹ entity ti tẹjade tẹlẹ
bootstrap-entity-published = Entity node ti tẹjade
bootstrap-acl-published = ACL node ti tẹjade
bootstrap-group-published = Ẹgbẹ node ti tẹjade
bootstrap-root-acl-published = Root transport-gate ACL ti tẹjade
bootstrap-kind-registry-hydrated = Kind registry ti kun lati manifest
bootstrap-lifecycle-manifest-pin-update-failed = Pin/update ti kuna lẹhin fipamọ lifecycle
bootstrap-lifecycle-manifest-published = Manifest ti ṣe imudojuiwọn ti tẹjade lẹhin awọn iyipada lifecycle
bootstrap-lifecycle-manifest-publish-failed = Ko le tẹjade manifest lẹhin awọn iyipada lifecycle
bootstrap-entity-lifecycle-updated = Lifecycle entity ti ṣe imudojuiwọn ninu IPFS
bootstrap-entity-lifecycle-update-failed = Ko le kọ imudojuiwọn lifecycle entity si IPFS
bootstrap-entity-node-shutdown-updated = Entity node ti ṣe imudojuiwọn nigba pipade
bootstrap-entity-registry-not-in-manifest = Entity wa ninu registry ṣugbọn ko wa ninu manifest; n fo
plugin-outbox-drain-limit = Isuna ipadanu plugin outbox ti pari; n ṣe idaduro awọn envelope to ku
plugin-outbox-congested = Plugin outbox ti kún; awọn envelope le sọnu ti ikanni ba kun
plugin-envelope-local-gate-closed = Envelope plugin: ilẹkun fifiranṣẹ agbegbe ti wa ni pipade
plugin-envelope-local-timeout = Envelope plugin: fifiranṣẹ agbegbe ti pari akoko
plugin-envelope-recipient-invalid = Envelope plugin: DID olugba ko wulo; ti fo
plugin-envelope-build-failed = Envelope plugin: ko le kọ ifiranṣẹ; ti fo
plugin-envelope-remote-limit = Envelope plugin: opin jiṣẹ ti o jinna ti de; envelope ti ju silẹ
scheduled-dispatch-error = Aṣiṣe fifiranṣẹ ti ṣeto
scheduled-dispatch-manifest-writer-unavailable = Fifiranṣẹ ti ṣeto: akọwe manifest ko ṣetan; ipo entity si tun n duro
manifest-pin-update-failed = Manifest pin_update ti kuna
bootstrap-kind-registry-fetch-log-failed = Ko le gba kind node fun registry
bootstrap-entity-state-update-fetch-failed = Ko le gba entity node fun imudojuiwọn ipo
schedule-stale-dispatch-skipped = Fifiranṣẹ ti ṣeto ti fo: iṣeto atijọ
schedule-random-reschedule-failed = Ko le tun ṣeto iṣẹ aileto
schedule-random-create-failed = Ko le ṣẹda iṣẹ aileto to n bọ
schedule-random-chain-stopped = Ẹwọn iṣeto aileto ti duro: ti rọpo nipasẹ asọye tuntun
schedule-entity-not-found = Fifiranṣẹ ti ṣeto: entity ko ri
schedule-dispatch-firing = Fifiranṣẹ ti ṣeto n jọ
bootstrap-kind-registry-extends-failed = Ko le yanjú ẹwọn extends kind fun registry
bootstrap-entity-registry-fetch-failed = Ko le gba entity node
bootstrap-entity-registry-kind-missing = Kind ko wa ninu manifest; n fo entity
bootstrap-entity-registry-kind-fetch-failed = Ko le gba kind node
bootstrap-entity-registry-kind-extends-failed = Ko le yanjú ẹwọn extends kind
bootstrap-manifest-fetch-failed = Ko le gba runtime manifest
bootstrap-minimal-manifest-failed = Ko le bẹrẹ manifest kekere
bootstrap-entity-state-save-failed = Ko le fipamọ awọn ipo entity
bootstrap-entity-state-shutdown-aborted = Pipade ti fagile; runtime si tun n ṣiṣẹ ki ipo le fipamọ nigba pipade to n bọ
bootstrap-root-cid-shutdown-persist-failed = Ko le fipamọ root_cid lakoko pipade
bootstrap-root-cid-shutdown-publish-succeeded = Titẹjade runtime_ipns lakoko pipade ti ṣaṣeyọri
bootstrap-root-cid-shutdown-publish-failed = Titẹjade runtime_ipns lakoko pipade ti kuna
bootstrap-root-cid-shutdown-publish-timeout = Titẹjade runtime_ipns lakoko pipade ti pari akoko
bootstrap-endpoint-close-timeout = Pipade endpoint ti pari akoko lẹhin iṣẹju marun; fipa mu lati jade
bootstrap-endpoint-close-stuck = Endpoint si tun wa ninu awọn iṣẹ ti n fo lẹhin iṣẹju mẹwa; ti ju silẹ laisi pipade ọlọ́gbọ́n
bootstrap-envelope-delivery-failed = Jiṣẹ envelope plugin ti kuna; envelope ti ju silẹ
bootstrap-envelope-open-failed = Envelope plugin: ṣiṣi outbox ti kuna; envelope ti ju silẹ
boot-minimal-manifest-not-found = Ko ri runtime root CID ninu IPNS; n bẹrẹ manifest kekere
boot-minimal-manifest-bootstrapped = Manifest kekere ti bẹrẹ
boot-kinds-overlay-no-change = Kinds overlay ko yi manifest pada
boot-kinds-overlay-applied = Kinds overlay ti lo
boot-load-manifest-for-acl-cache-failed = Ko le gba manifest lati kun ACL cache
boot-root-acl-loaded-from-manifest = Root transport-gate ACL ti gba lati manifest
boot-root-acl-load-failed = Ko le gba root ACL lati manifest
boot-group-loaded-into-cache = Ẹgbẹ ti gba si cache
boot-group-load-failed = Ko le gba ẹgbẹ nigba ibẹrẹ
boot-root-acl-loaded-into-cache = Root ACL ti gba si cache
boot-root-acl-load-cache-failed = Ko le gba root ACL nigba ibẹrẹ
boot-reconciled-owners-persist-failed = Ko le fipamọ awọn oniwun ti ṣe irẹpọ si config.yaml
boot-reconciled-owners-published = Awọn oniwun ti ṣe irẹpọ lati config.yaml/--owner si manifest nigba ibẹrẹ
boot-reconciled-owners-manifest-failed = Ko le ṣe irẹpọ awọn oniwun si manifest nigba ibẹrẹ
boot-no-root-entity = Ko si root entity ti forukọsilẹ fun default config root
boot-default-root-config-populated = Default config root ti kun
boot-default-root-config-populate-failed = Ko le kun default config root
boot-entity-load-processed = Plugin entity ti gba
plugin-envelope-local-recipient-unknown = Envelope plugin: olugba agbegbe ti a ko mọ; ti fo
plugin-envelope-local-dispatch-start = Envelope plugin: fifiranṣẹ agbegbe ti bẹrẹ
plugin-envelope-local-dispatch-finish = Envelope plugin: fifiranṣẹ agbegbe ti pari
plugin-envelope-local-dispatch-failed = Envelope plugin: fifiranṣẹ agbegbe ti kuna
plugin-envelope-create-requests-ignored = Envelope plugin: awọn ibeere ẹda ti fojufo laisi ọrọ-ọrọ side-effect
ma-create-entity-already-exists = ma_create_entity: entity ti wa tẹlẹ; n ṣetọju entity lọwọlọwọ
ma-create-entity-kind-missing = ma_create_entity: kind ko wa ninu registry; ti fo
ma-create-entity-invalid-behaviour = ma_create_entity: itọkasi behaviour ko wulo; ti fo
crud-message-rejected = Ifiranṣẹ CRUD ti kọ
inbox-message-rejected = Ifiranṣẹ inbox ti kọ
genesis-kind-owner-only = Oniwun runtime nikan le ṣẹda entity ti genesis kind
routing-prefix-invalid = Aṣa ipa-ọ̀nà kò tọ́; lo okun ti kò ṣofo láìsí '#', '/' tàbí àyè
boot-phase-invalid = ànímọ́ boot_phase kò tọ́: gbọ́dọ̀ jẹ́ nọ́mbà odidi tí kì í ṣe odi

runtime-root-published = Gbingbong runtime ti wà jáde sí IPNS
runtime-root-publish-failed = Kuna lati tẹjade gbingbong runtime sí IPNS
runtime-root-publish-timeout = Titẹjade gbingbong runtime sí IPNS ti pari akoko
root-cid-persist-failed = Ko le fipamọ root_cid sínú config

# embedded IPFS node and missing boot keys
boot-generated-headless-config = A ti dá config headless.
boot-initialising-new-identity = Ń bẹ̀rẹ̀ ìdánimọ̀ runtime tuntun.
boot-kinds-cid-usage-invalid = kinds CID kò tọ́
boot-no-config-found = A kò rí config kankan.
boot-root-cid-reset = root CID ti tún ṣe
boot-root-cid-usage-invalid = root CID kò tọ́
boot-runtime-ipfs-service-disabled = Iṣẹ́ olùtẹ̀jáde IPFS ti díná
boot-runtime-ipfs-service-enabled = Iṣẹ́ olùtẹ̀jáde IPFS ti ṣí
entity-dispatched = A ti rán ìfiránṣẹ́ sí ẹ̀dá
entity-not-found = A kò rí ẹ̀dá, ń pa ìfiránṣẹ́ rẹ́
inbox-message-received = A gba ìfiránṣẹ́ inbox
reply-sent = A ti rán ìdáhùn
embedded-network-started = Nẹ́tíwọ́kì IPFS àfisínú ti bẹ̀rẹ̀
embedded-listener-error = Àṣìṣe olùgbọ́ IPFS àfisínú
embedded-dht-publish-failed = Ìtẹ̀jáde DHT kùnà
embedded-dht-publish-complete = Ìtẹ̀jáde DHT ti parí
embedded-dht-publish-deferred = Ń fi ìtẹ̀jáde DHT sún síwájú títí ìbéèrè bootstrap yóò fi parí
embedded-dht-retrying = Ń gbìyànjú ìtẹ̀jáde DHT lẹ́ẹ̀kan sí i
embedded-dht-bootstrap-incomplete = Bootstrap DHT kò parí
embedded-dht-provider-announcing = Ń kéde àkọsílẹ̀ olùpèsè lórí DHT
embedded-dht-provider-discovered = A ti rí olùpèsè DHT fún búlọ́kì
embedded-block-requesting = Ń béèrè búlọ́kì lọ́wọ́ peer IPFS
embedded-block-fetched = A ti gba búlọ́kì àfisínú nípasẹ̀ IPFS
embedded-block-peer-failed = Peer IPFS kò fi búlọ́kì náà
embedded-mdns-discovered = A ti rí peer IPFS agbègbè nípasẹ̀ mDNS
embedded-relay-reserving = Ń ń béèrè fún ìpamọ́ relay ìyíka
embedded-relay-reserved = Ìpamọ́ relay ìyíka ti ṣẹ
embedded-direct-connection = A ti fi ọ̀nà pípa ihò ṣe ìsopọ̀ tààràtà
embedded-bitswap-stream-limit = Ń da sítírímù Bitswap tí ń wọlé nù: ọ̀pọ̀ sítírímù lẹ́sẹẹsẹ jù
embedded-bitswap-stream-read-failed = Kíkà sítírímù Bitswap kùnà
embedded-bitswap-unsolicited-block = Ń pa búlọ́kì Bitswap tí a kò béèrè rẹ́
embedded-bitswap-reply-failed = Fífi ìdáhùn Bitswap ránṣẹ́ kùnà
embedded-serve-skipped = A kò ń pèsè búlọ́kì
embedded-ipns-published = A ti tẹ̀jáde àkọsílẹ̀ IPNS àfisínú
embedded-ipns-record-rejected = Ń da àkọsílẹ̀ IPNS tí ìjẹ́rìí rẹ̀ kùnà nù
embedded-ipns-lookup-failed = Wíwá IPNS lórí IPFS kùnà
embedded-store-quota-reclaimed = Ilé ìpamọ́ búlọ́kì ti kọjá kóòtà: a ti gba àwọn búlọ́kì tí a kò tọ́kasí padà
embedded-store-gc-failed = Ìkójọ ìdọ̀tí ilé ìpamọ́ búlọ́kì kùnà nígbà tí ń ṣí ààyè fún búlọ́kì tuntun
embedded-pin-updated = A ti ṣe àtúnṣe pin àfisínú
embedded-gc-removed = Ìkójọ ìdọ̀tí ilé ìpamọ́ búlọ́kì àfisínú ti yọ àwọn búlọ́kì kúrò
