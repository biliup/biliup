-- 自动分派默认为新房间的策略；已有房间保留原来的节点或未分派状态。
ALTER TABLE fleet_rooms ADD COLUMN auto_node INTEGER NOT NULL DEFAULT 0 CHECK (auto_node IN (0, 1));
ALTER TABLE fleet_rooms ADD COLUMN idle_release INTEGER NOT NULL DEFAULT 0 CHECK (idle_release IN (0, 1));
-- 首次认领可绑定正在录制的直播间，不重启它的录制进程。
ALTER TABLE fleet_rooms ADD COLUMN origin_local_id INTEGER;
CREATE INDEX fleet_rooms_auto ON fleet_rooms (node_id, id) WHERE auto_node = 1 AND paused = 0 AND deleted_at IS NULL;

-- 本机节点本身不触发 Fleet 模式。只有管理员签发的票据能授权同步自定义设置。
ALTER TABLE fleet_nodes ADD COLUMN local_member INTEGER NOT NULL DEFAULT 0;
ALTER TABLE fleet_nodes ADD COLUMN trust_room_settings INTEGER NOT NULL DEFAULT 0;
ALTER TABLE fleet_join_tokens ADD COLUMN trust_room_settings INTEGER NOT NULL DEFAULT 0;

-- 在节点交出房间前先持久化配置，断线重连时可以继续交接。
CREATE TABLE fleet_room_intake (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    source   INTEGER NOT NULL, -- 0 表示控制面本机
    local_id INTEGER NOT NULL,
    url      TEXT NOT NULL,
    payload  TEXT NOT NULL,
    approved INTEGER NOT NULL,
    UNIQUE (source, local_id)
);
