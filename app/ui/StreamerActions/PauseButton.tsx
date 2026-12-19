import React, { useRef } from 'react';
import { useSWRConfig } from 'swr';
import useSWRMutation from 'swr/mutation';
import { Button } from '@douyinfe/semi-ui';
import type { ButtonProps } from '@douyinfe/semi-ui/lib/es/button';
import { IconPause, IconPlay } from '@douyinfe/semi-icons';
import { fetcher, LiveStreamerEntity, proxy } from '@/app/lib/api-streamer';
import { boundedTasks } from '@/app/lib/bounded-tasks';
import { revalidateStreamers } from '@/app/lib/markers';

interface PauseButtonProps extends Omit<ButtonProps, 'onClick' | 'icon' | 'theme' | 'onError'> {
    streamer: LiveStreamerEntity;
    onSuccess?: () => void;
    onError?: (error: Error) => void;
}

export interface ToggleTargetSelection {
    toToggle: LiveStreamerEntity[];
    skippedCount: number;
    missingIds: number[];
}

export interface DesiredPauseExecutionResult {
    toggledIds: number[];
    skippedCount: number;
    failedIds: number[];
    missingIds: number[];
    firstError?: unknown;
}

// 暂停主播
// 走统一的响应处理：未登录跳转登录页，没有权限时提示，其它失败抛给调用方
export const pauseStreamer = (url: string) => proxy(url, { method: 'PUT' });

/**
 * `/v1/streamers/{id}/pause` 是无状态翻转（toggle）接口：
 * 基于最新服务端状态严格筛选「当前是否已暂停 !== 目标是否暂停」且未被控制面托管的直播间，
 * 确保并发或缓存滞后窗口内绝不把已暂停房间误恢复为活跃，也不会把已恢复房间误暂停。
 */
export function selectToggleTargets(
    freshItems: readonly LiveStreamerEntity[],
    targetIds: Iterable<number>,
    wantPaused: boolean,
    managedIds?: ReadonlySet<number>
): ToggleTargetSelection {
    const uniqueIds = Array.from(new Set(targetIds));
    const freshById = new Map(freshItems.map((item) => [item.id, item]));
    const toToggle: LiveStreamerEntity[] = [];
    const missingIds: number[] = [];
    let skippedCount = 0;

    for (const id of uniqueIds) {
        if (managedIds?.has(id)) {
            skippedCount += 1;
            continue;
        }
        const current = freshById.get(id);
        if (!current) {
            missingIds.push(id);
            skippedCount += 1;
            continue;
        }
        const currentlyPaused = current.status === 'Pause';
        if (currentlyPaused === wantPaused) {
            skippedCount += 1;
            continue;
        }
        toToggle.push(current);
    }

    return { toToggle, skippedCount, missingIds };
}

/**
 * 先绕过本地旧缓存重新拉取服务端实时状态，再仅对仍需翻转的目标直播间有界并发调用 toggle 接口。
 */
export async function executeDesiredPauseChanges(
    targetIds: Iterable<number>,
    wantPaused: boolean,
    {
        managedIds,
        fetchFreshStreamers = () =>
            fetcher('/v1/streamers', { cache: 'no-store' }) as Promise<LiveStreamerEntity[]>,
        toggleStreamer = (id: number) => pauseStreamer(`/v1/streamers/${id}/pause`),
    }: {
        managedIds?: ReadonlySet<number>;
        fetchFreshStreamers?: () => Promise<LiveStreamerEntity[]>;
        toggleStreamer?: (id: number) => Promise<unknown>;
    } = {}
): Promise<DesiredPauseExecutionResult> {
    const freshItems = await fetchFreshStreamers();
    const { toToggle, skippedCount, missingIds } = selectToggleTargets(
        freshItems,
        targetIds,
        wantPaused,
        managedIds
    );
    if (toToggle.length === 0) {
        return { toggledIds: [], skippedCount, failedIds: [], missingIds };
    }

    const results = await boundedTasks(toToggle, (item) => toggleStreamer(item.id));
    const toggledIds: number[] = [];
    const failedIds: number[] = [];
    let firstError: unknown;

    results.forEach((result, index) => {
        const id = toToggle[index].id;
        if (result.status === 'fulfilled') {
            toggledIds.push(id);
        } else {
            failedIds.push(id);
            if (firstError === undefined) firstError = result.reason;
        }
    });

    return { toggledIds, skippedCount, failedIds, missingIds, firstError };
}

export const PauseButton: React.FC<PauseButtonProps> = ({
    streamer,
    onSuccess,
    onError,
    type = 'tertiary',
    loading,
    disabled,
    ...rest
}) => {
    const { mutate } = useSWRConfig();
    const inFlightRef = useRef(false);

    const { trigger: pauseTrigger, isMutating } = useSWRMutation(
        `/v1/streamers/${streamer.id}/pause`,
        pauseStreamer
    );

    const handlePause = async () => {
        if (inFlightRef.current || isMutating || disabled || loading) return;
        inFlightRef.current = true;
        try {
            await pauseTrigger();
            // 重新加载概览页、完整列表与分页列表缓存
            await revalidateStreamers(mutate);
            onSuccess?.();
        } catch (error) {
            console.error('暂停失败:', error);
            onError?.(error as Error);
        } finally {
            inFlightRef.current = false;
        }
    };

    return (
        <Button
            onClick={handlePause}
            icon={streamer.status === 'Pause' ? <IconPlay /> : <IconPause />}
            theme="borderless"
            type={type}
            loading={loading ?? isMutating}
            disabled={Boolean(disabled || isMutating)}
            {...rest}
            aria-label={streamer.status === 'Pause' ? '恢复监控' : '暂停监控'}
        />
    );
};
