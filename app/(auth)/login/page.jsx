'use client'

import React, {useState, useRef} from 'react';
import {Form, Checkbox, Button, Toast, Banner} from '@douyinfe/semi-ui';
import styles from './index.module.scss';
import {apiFetch} from "../../lib/api-streamer";
import {resolveLoginDestination} from "../../lib/login-redirect";
import useSWR from "swr";

const fetcher = async (url) => {
    const res = await apiFetch(url);
    if (res.status === 404) {
        const payload = await res.json().catch(() => ({}));
        return {
            initialized: false,
            setupTokenRequired: Boolean(payload?.setup_token_required),
        };
    }
    if (!res.ok) {
        throw new Error(`HTTP ${res.status}`);
    }
    return {
        initialized: true,
        setupTokenRequired: false,
    };
};

const Component = () => {
    const [username, setUsername] = useState('biliup');
    const [password, setPassword] = useState('');
    const [setupToken, setSetupToken] = useState('');
    const [forceSetupToken, setForceSetupToken] = useState(false);
    const [remember, setRemember] = useState(false);
    const [loading, setLoading] = useState(false);
    const formApi = useRef(null);

    // 使用 SWR 检查用户是否存在
    const { data, error, isLoading } = useSWR('/v1/users/biliup', fetcher, {
        revalidateOnFocus: false,
        revalidateOnReconnect: false,
        shouldRetryOnError: false
    });

    // 仅当接口明确返回 404 时进入首次注册模式；5xx 或网络错误保持登录模式，避免误导
    const isRegisterMode = data?.initialized === false;
    const setupTokenRequired = isRegisterMode && (Boolean(data?.setupTokenRequired) || forceSetupToken);

    // 处理表单提交
    const handleSubmit = async () => {
        if (!username.trim() || !password) {
            Toast.error('请填写用户名和密码');
            return;
        }
        if (setupTokenRequired && !setupToken.trim()) {
            Toast.error('请输入一次性安装令牌');
            return;
        }

        // 提交前执行表单规则校验（注册模式下包含确认密码一致性与安装令牌），
        // 校验失败时 Semi 会在对应字段下方展示错误信息
        try {
            await formApi.current?.validate();
        } catch {
            return;
        }

        setLoading(true);

        try {
            const endpoint = isRegisterMode ? '/v1/users/register' : '/v1/users/login';
            const trimmedSetupToken = setupToken.trim();
            const payload = isRegisterMode
                ? {
                    username: username.trim(),
                    password,
                    ...(trimmedSetupToken && { setup_token: trimmedSetupToken }),
                }
                : {
                    username: username.trim(),
                    password,
                    ...(remember && { remember }),
                };
            const response = await apiFetch(endpoint, {
                method: 'POST',
                headers: {
                    'Content-Type': 'application/json',
                },
                body: JSON.stringify(payload),
            });

            if (response.ok) {
                Toast.success(isRegisterMode ? '注册成功' : '登录成功');
                const urlParams = new URLSearchParams(window.location.search);
                const nextPath = urlParams.get('next');
                if (nextPath) {
                    const destination = resolveLoginDestination(nextPath, window.location.origin);
                    if (destination) {
                        window.location.assign(destination);
                        return;
                    }
                }
                window.location.assign('/');
            } else {
                if (isRegisterMode && response.status === 403) {
                    setForceSetupToken(true);
                }
                const result = await response.json().catch(() => ({}));
                Toast.error(result.message || (isRegisterMode ? '注册失败' : '登录失败'));
            }
        } catch (err) {
            Toast.error('网络错误，请稍后重试');
            console.error('Submit error:', err);
        } finally {
            setLoading(false);
        }
    };

    // 加载中状态
    if (isLoading) {
        return (
            <div className={styles.frame}>
                <div className={styles.main}>
                    <div className={styles.login}>
                        <div style={{ textAlign: 'center', padding: '50px' }}>
                            加载中...
                        </div>
                    </div>
                </div>
            </div>
        );
    }

    return (
        <div className={styles.frame}>
            <div className={styles.main}>
                <div className={styles.login}>
                    <div className={styles.component66}>
                        <img
                            src="/logo.png"
                            className={styles.logo}
                            alt="logo"
                        />
                        <div className={styles.header}>
                            <p className={styles.title}>
                                {isRegisterMode ? '欢迎注册' : '欢迎回来'}
                            </p>
                            <p className={styles.text3}>
                                <span className={styles.text}>
                                    {isRegisterMode ? '注册' : '登录'}
                                </span>
                                <span className={styles.text2}>&nbsp;biliup&nbsp;</span>
                                <span className={styles.text}>账户</span>
                            </p>
                        </div>
                    </div>
                    <div className={styles.form}>
                        {error && (
                            <Banner
                                type="warning"
                                fullMode={false}
                                closeIcon={null}
                                description="无法获取账户初始化状态，请检查服务端连接后刷新页面重试"
                                style={{ alignSelf: 'stretch' }}
                            />
                        )}
                        <Form className={styles.inputs} getFormApi={(api) => (formApi.current = api)}>
                            <Form.Input
                                label={{ text: "用户名" }}
                                field="username"
                                fieldStyle={{ padding: 0 }}
                                className={styles.formField}
                                initValue='biliup'
                                autoComplete="username"
                                placeholder={isRegisterMode ? "设置管理员用户名" : "输入用户名"}
                                onChange={setUsername}
                            />
                            <Form.Input
                                label={{ text: "密码" }}
                                field="password"
                                type="password"
                                placeholder={isRegisterMode ? "设置密码（至少 8 个字符）" : "输入密码"}
                                autoComplete={isRegisterMode ? "new-password" : "current-password"}
                                fieldStyle={{ padding: 0 }}
                                className={styles.formField}
                                value={password}
                                onChange={setPassword}
                            />
                            {isRegisterMode && (
                                <Form.Input
                                    label={{ text: "确认密码" }}
                                    field="confirmPassword"
                                    type="password"
                                    placeholder="再次输入密码"
                                    fieldStyle={{ padding: 0 }}
                                    className={styles.formField}
                                    rules={[
                                        { required: true, message: '请再次输入密码' },
                                        {
                                            validator: (rule, value) => value === password,
                                            message: '两次密码输入不一致'
                                        }
                                    ]}
                                />
                            )}
                            {setupTokenRequired && (
                                <Form.Input
                                    label={{ text: "一次性安装令牌" }}
                                    field="setupToken"
                                    mode="password"
                                    placeholder="输入服务端启动日志中的 Setup Token"
                                    autoComplete="off"
                                    extraText="请查看服务端启动日志或环境变量 BILIUP_SETUP_TOKEN"
                                    fieldStyle={{ padding: 0 }}
                                    className={styles.formField}
                                    onChange={setSetupToken}
                                    rules={[
                                        { required: true, message: '请输入一次性安装令牌' },
                                        {
                                            validator: (_rule, value) => Boolean(value && value.trim()),
                                            message: '请输入一次性安装令牌'
                                        }
                                    ]}
                                />
                            )}
                        </Form>
                        {!isRegisterMode && (
                            <Checkbox
                                type="default"
                                className={styles.checkbox}
                                checked={remember}
                                onChange={(e) => setRemember(e.target.checked)}
                            >
                                记住我
                            </Checkbox>
                        )}
                        <Button
                            theme="solid"
                            block
                            loading={loading}
                            onClick={handleSubmit}
                        >
                            {isRegisterMode ? '注册' : '登录'}
                        </Button>
                        {!isRegisterMode && (
                            <div style={{ marginTop: '16px', textAlign: 'center', color: 'var(--semi-color-text-2)', fontSize: '13px' }}>
                                忘记密码？请超级管理员在「用户管理」中重置，或在服务器上运行
                                <code style={{ margin: '0 4px' }}>biliup user reset-password 用户名</code>
                            </div>
                        )}
                        {isRegisterMode && (
                            <div style={{ marginTop: '16px', textAlign: 'center', color: 'var(--semi-color-text-2)' }}>
                                <span style={{ fontSize: '14px' }}>
                                    注册即表示同意
                                    <a href="/terms" style={{ color: 'var(--semi-color-primary)' }}>用户协议</a>
                                    和
                                    <a href="/privacy" style={{ color: 'var(--semi-color-primary)' }}>隐私政策</a>
                                </span>
                            </div>
                        )}
                    </div>
                </div>
            </div>
        </div>
    );
}

export default Component;
