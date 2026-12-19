-- 模式 2 主机让出后半段（崩溃补投或断连重连让位）的标记随 ha_sessions 落库，
-- 防止主机在距下播不足 SKEW_MS（2 分钟）时重启导致 yielded 丢失、备机误判已录到下播而删掉尾段。
ALTER TABLE ha_sessions ADD COLUMN yielded INTEGER NOT NULL DEFAULT 0 CHECK (yielded IN (0, 1));
