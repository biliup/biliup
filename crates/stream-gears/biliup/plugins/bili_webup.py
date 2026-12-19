import asyncio
import base64
import hashlib
import json
import math
import os
import re
import sys
import time
import urllib.parse
from dataclasses import asdict, dataclass, field, InitVar
from json import JSONDecodeError
from os.path import splitext, basename
from typing import Union, Any, List, Optional, Callable
from urllib import parse
from urllib.parse import quote

import aiohttp
import requests
import requests.utils
try:
    import rsa
except ImportError:  # pragma: no cover - optional runtime dependency
    rsa = None
import xml.etree.ElementTree as ET
from requests.adapters import HTTPAdapter, Retry

import logging
from typing import NamedTuple


logger = logging.getLogger('biliup')


def _safe_response_status(response):
    """Return only fixed, non-credential status fields for logging."""
    if not isinstance(response, dict):
        return {"type": type(response).__name__}
    return {key: response[key] for key in ("code", "OK") if key in response}


class FileInfo(NamedTuple):
    video: str
    danmaku: Optional[str] = None


class BiliWeb:
    def __init__(
        self,
        principal,
        data,
        user,
        user_cookie='cookies.json',
        submit_api: Optional[str] = 'web',
        copyright: int = 2,
        postprocessor: Optional[Callable] = None,
        dtime: Optional[int] = None,
        dynamic='',
        lines: Optional[str] = 'AUTO',
        threads: int = 3,
        tid: int = 122,
        tid_v2: Optional[int] = None,
        tags: Optional[List[str]] = None,
        cover_path=None,
        description='',
        credits=[],
    ):
        """
        :param principal:
        :param data:
        :param user_cookie: 投稿用户cookie文件
        :param submit_api:
        :param copyright:
        :param postprocessor:
        :param dtime: 延时发布时间。需距离提交大于4小时，格式为10位时间戳
        :param dynamic:
        :param lines: 上传线路
        :param threads: 上传线程数
        :param tid: 稿件分区
        :param tid_v2: 新版稿件分区（可选）
        :param tags: 稿件标签
        :param cover_path: 稿件封面路径
        :param description: 视频简介
        :param credits: ???
        """
        self.principal = principal
        self.data: dict = data
        self.persistence_path = 'bili.cookie'
        self.post_processor = postprocessor
        if tags is None:
            tags = []
        else:
            tags = [str(tag).format(streamer=self.data['name']) for tag in tags]
        self.user = user # 旧版本的登录用户
        self.user_cookie = user_cookie # 新版本的登录用户cookie文件
        self.lines = lines
        self.submit_api = submit_api or 'web'
        self.threads = threads
        self.tid = tid
        self.tid_v2 = tid_v2
        self.tags = tags
        self.cover_path = cover_path
        self.desc = description
        self.credits = credits
        self.dynamic = dynamic
        self.copyright = copyright
        self.dtime = dtime

    def upload(
        self,
        file_list: List[FileInfo],
        database_row_id: int = 0
    ) -> List[FileInfo]:
        '''
        上传视频
        :param file_list: 视频文件名列表
        :param database_row_id: 数据库行ID
        :return: 上传结果
        '''
        logger.info(f"开始上传视频 {database_row_id}")
        video = Data()
        video.dynamic = self.dynamic
        with BiliBili(video) as bili:
            bili.app_key = self.user.get('app_key')
            bili.appsec = self.user.get('appsec')
            bili.login(self.persistence_path, self.user_cookie)
            for file in file_list:
                video_part = bili.upload_file(file.video, self.lines, self.threads)  # 上传视频
                video_part['title'] = video_part['title'][:80]
                video.append(video_part)  # 添加已经上传的视频
            video.title = self.data["format_title"][:80]  # 稿件标题限制80字
            if self.credits:
                video.desc_v2 = self.creditsToDesc_v2()
            else:
                video.desc_v2=[{
                    "raw_text": self.desc,
                    "biz_id": "",
                    "type": 1
                }]
            video.desc = self.desc
            video.copyright = self.copyright
            if self.copyright == 2:
                video.source = self.data["url"]  # 添加转载地址说明
            # 设置视频分区,默认为174 生活，其他分区
            video.tid = self.tid
            if self.tid_v2 is not None:
                video.tid_v2 = self.tid_v2
            video.set_tag(self.tags)
            if self.dtime:
                video.delay_time(int(time.time()) + self.dtime)
            if self.cover_path:
                video.cover = bili.cover_up(self.cover_path).replace('http:', '')
            ret = bili.submit(self.submit_api)  # 提交视频
        logger.info("上传成功: %s", _safe_response_status(ret))
        return file_list

    def creditsToDesc_v2(self):
            desc_v2 = []
            desc_v2_tmp = self.desc
            for credit in self.credits:
                try :
                    num = desc_v2_tmp.index("@credit")
                    desc_v2.append({
                        "raw_text": " "+desc_v2_tmp[:num],
                        "biz_id": "",
                        "type": 1
                    })
                    desc_v2.append({
                        "raw_text": credit["username"],
                        "biz_id": str(credit["uid"]),
                        "type": 2
                    })
                    self.desc = self.desc.replace(
                        "@credit", "@"+credit["username"]+"  ", 1)
                    desc_v2_tmp = desc_v2_tmp[num+7:]
                except ValueError:
                    logger.error('简介中的@credit占位符少于credits的数量,替换失败')
            desc_v2.append({
                "raw_text": " "+desc_v2_tmp,
                "biz_id": "",
                "type": 1
            })
            desc_v2[0]["raw_text"] = desc_v2[0]["raw_text"][1:]  # 开头空格会导致识别简介过长
            return desc_v2

class BiliBili:
    def __init__(self, video: 'Data'):
        self.app_key = None
        self.appsec = None
        if self.app_key is None or self.appsec is None:
            self.app_key = 'ae57252b0c09105d'
            self.appsec = 'c75875c596a69eb55bd119e74b07cfe3'
        self.__session = requests.Session()
        self.video = video
        self.__session.mount('https://', HTTPAdapter(max_retries=Retry(total=5)))
        self.__session.headers.update({
            'user-agent': "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/63.0.3239.108",
            'referer': "https://www.bilibili.com/",
            'connection': 'keep-alive'
        })
        self.cookies = None
        self.access_token = None
        self.refresh_token = None
        self.account = None
        self.__bili_jct = None
        self._auto_os = None
        self.persistence_path = 'engine/bili.cookie'

    def check_tag(self, tag):
        r = self.__session.get("https://member.bilibili.com/x/vupre/web/topic/tag/check?tag=" + tag).json()
        if r["code"] == 0:
            return True
        else:
            return False

    def get_qrcode(self):
        params = {
            "appkey": "4409e2ce8ffd12b8",
            "local_id": "0",
            "ts": int(time.time()),
        }
        params["sign"] = hashlib.md5(
            f"{urllib.parse.urlencode(params)}59b43e04ad6965f34319062b478f83dd".encode()).hexdigest()
        response = self.__session.post("https://passport.bilibili.com/x/passport-tv-login/qrcode/auth_code", data=params,
                                       timeout=5)
        r = response.json()
        if r and r["code"] == 0:
            return r

    async def login_by_qrcode(self, value):
        params = {
            "appkey": "4409e2ce8ffd12b8",
            "auth_code": value["data"]["auth_code"],
            "local_id": "0",
            "ts": int(time.time()),
        }
        params["sign"] = hashlib.md5(
            f"{urllib.parse.urlencode(params)}59b43e04ad6965f34319062b478f83dd".encode()).hexdigest()
        for i in range(0, 120):
            await asyncio.sleep(1)
            response = self.__session.post("https://passport.bilibili.com/x/passport-tv-login/qrcode/poll", data=params,
                                           timeout=5)
            r = response.json()
            if r and r["code"] == 0:
                return r
        raise TimeoutError("Qrcode timeout")

    def tid_archive(self, cookies):
        requests.utils.add_dict_to_cookiejar(self.__session.cookies, cookies)
        response = self.__session.get("https://member.bilibili.com/x/vupre/web/archive/pre")
        return response.json()

    def myinfo(self, cookies):
        requests.utils.add_dict_to_cookiejar(self.__session.cookies, cookies)
        response = self.__session.get('https://api.bilibili.com/x/space/myinfo')
        return response.json()

    def login(self, persistence_path, user_cookie):
        self.persistence_path = user_cookie
        if os.path.isfile(self.persistence_path):
            print('使用持久化内容上传')
            self.load()
        if self.cookies:
            try:
                self.login_by_cookies(self.cookies)
            except:
                logger.exception('login error')
                self.login_by_password(**self.account)
        else:
            self.login_by_password(**self.account)
        self.store()

    def load(self):
        try:
            with open(self.persistence_path) as f:
                self.cookies = json.load(f)
                self.access_token = self.cookies['token_info']['access_token']
                self.refresh_token = self.cookies['token_info']['refresh_token']
        except (JSONDecodeError, KeyError):
            logger.exception('加载cookie出错')

    def store(self):
        base = dict(self.cookies) if isinstance(self.cookies, dict) else {}
        if 'cookie_info' in base and isinstance(base['cookie_info'], dict) and isinstance(base['cookie_info'].get('cookies'), list):
            cookie_info = {
                **base['cookie_info'],
                'cookies': list(base['cookie_info']['cookies']),
            }
        else:
            flat_source = {
                k: v for k, v in base.items()
                if k not in {'cookie_info', 'token_info', 'sso', 'platform', 'access_token', 'refresh_token'}
                and isinstance(v, str)
            }
            if not flat_source:
                flat_source = self.__session.cookies.get_dict()
            cookie_info = {
                'cookies': [{'name': k, 'value': v} for k, v in flat_source.items()]
            }

        existing_token_info = base.get('token_info') if isinstance(base.get('token_info'), dict) else {}
        token_info = {
            **existing_token_info,
            'access_token': self.access_token,
            'refresh_token': self.refresh_token,
        }
        payload = {
            key: value
            for key, value in base.items()
            if key in {'sso', 'platform'}
        }
        payload['cookie_info'] = cookie_info
        payload['token_info'] = token_info
        self.cookies = payload

        parent = os.path.dirname(self.persistence_path)
        if parent:
            os.makedirs(parent, exist_ok=True)
        fd = os.open(self.persistence_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(payload, f)

    def send_sms(self, phone_number, country_code):
        params = {
            "actionKey": "appkey",
            "appkey": "783bbb7264451d82",
            "build": 6510400,
            "channel": "bili",
            "cid": country_code,
            "device": "phone",
            "mobi_app": "android",
            "platform": "android",
            "tel": phone_number,
            "ts": int(time.time()),
        }
        sign = hashlib.md5(f"{urllib.parse.urlencode(params)}2653583c8873dea268ab9386918b1d65".encode()).hexdigest()
        payload = f"{urllib.parse.urlencode(params)}&sign={sign}"
        response = self.__session.post("https://passport.bilibili.com/x/passport-login/sms/send", data=payload,
                                       timeout=5)
        return response.json()

    def login_by_sms(self, code, params):
        params = dict(params)
        params.pop("sign", None)
        params["code"] = code
        appsec = (
            "2653583c8873dea268ab9386918b1d65"
            if params.get("appkey") == "783bbb7264451d82"
            else "59b43e04ad6965f34319062b478f83dd"
        )
        params["sign"] = hashlib.md5(
            f"{urllib.parse.urlencode(params)}{appsec}".encode()).hexdigest()
        response = self.__session.post("https://passport.bilibili.com/x/passport-login/login/sms", data=params,
                                       timeout=5)
        r = response.json()
        if r and r["code"] == 0:
            return r

    def login_by_password(self, username, password):
        if rsa is None:
            raise ImportError("rsa package is required for login_by_password")
        print('使用账号上传')
        key_hash, pub_key = self.get_key()
        encrypt_password = base64.b64encode(rsa.encrypt(f'{key_hash}{password}'.encode(), pub_key))
        payload = {
            "actionKey": 'appkey',
            "appkey": self.app_key,
            "build": 6270200,
            "captcha": '',
            "challenge": '',
            "channel": 'bili',
            "device": 'phone',
            "mobi_app": 'android',
            "password": encrypt_password,
            "permission": 'ALL',
            "platform": 'android',
            "seccode": "",
            "subid": 1,
            "ts": int(time.time()),
            "username": username,
            "validate": "",
        }
        response = self.__session.post("https://passport.bilibili.com/x/passport-login/oauth2/login", timeout=5,
                                       data={**payload, 'sign': self.sign(parse.urlencode(payload))})
        r = response.json()
        if r['code'] != 0 or r.get('data') is None or r['data'].get('cookie_info') is None:
            raise RuntimeError(f"password login failed: {_safe_response_status(r)}")
        try:
            cookies_list = list(r['data']['cookie_info']['cookies'])
            for cookie in cookies_list:
                self.__session.cookies.set(cookie['name'], cookie['value'])
                if 'bili_jct' == cookie['name']:
                    self.__bili_jct = cookie['value']
            self.access_token = r['data']['token_info']['access_token']
            self.refresh_token = r['data']['token_info']['refresh_token']
            self.cookies = {
                key: value
                for key, value in r['data'].items()
                if key in {'sso', 'platform'}
            }
            self.cookies['cookie_info'] = {
                **r['data']['cookie_info'],
                'cookies': cookies_list,
            }
            self.cookies['token_info'] = {
                **r['data']['token_info'],
                'access_token': self.access_token,
                'refresh_token': self.refresh_token,
            }
        except Exception as error:
            raise RuntimeError(
                f"password login response was incomplete: {_safe_response_status(r)}"
            ) from error
        return r

    def login_by_cookies(self, cookie):
        logger.info(f'{self.__class__.__name__}: login by cookies')
        cookies_dict = {c['name']: c['value'] for c in cookie['cookie_info']['cookies']}
        requests.utils.add_dict_to_cookiejar(self.__session.cookies, cookies_dict)
        if 'bili_jct' in cookies_dict:
            self.__bili_jct = cookies_dict['bili_jct']
        data = self.__session.get("https://api.bilibili.com/x/web-interface/nav", timeout=5).json()
        if data["code"] != 0:
            raise RuntimeError(f"cookie login failed: {_safe_response_status(data)}")
        print('使用cookies上传')

    def sign(self, param):
        return hashlib.md5(f"{param}{self.appsec}".encode()).hexdigest()

    def get_key(self):
        if rsa is None:
            raise ImportError("rsa package is required for get_key")
        url = "https://passport.bilibili.com/x/passport-login/web/key"
        payload = {
            'appkey': f'{self.app_key}',
            'sign': self.sign(f"appkey={self.app_key}"),
        }
        response = self.__session.get(url, params=payload, timeout=5)
        r = response.json()
        if r and r["code"] == 0:
            return r['data']['hash'], rsa.PublicKey.load_pkcs1_openssl_pem(r['data']['key'].encode())

    def probe(self):
        ret = self.__session.get('https://member.bilibili.com/preupload?r=probe', timeout=5).json()
        logger.info(f"线路:{ret['lines']}")
        data, auto_os = None, None
        min_cost = 0
        if ret['probe'].get('get'):
            method = 'get'
        else:
            method = 'post'
            data = bytes(int(1024 * 0.1 * 1024))
        for line in ret['lines']:
            start = time.perf_counter()
            try:
                test = self.__session.request(method, f"https:{line['probe_url']}", data=data, timeout=30)
            except requests.RequestException as exc:
                logger.warning("线路测速异常 %s: %s", line.get('query'), exc)
                continue
            cost = time.perf_counter() - start
            print(line['query'], cost)
            if test.status_code != 200:
                continue
            if not min_cost or min_cost > cost:
                auto_os = line
                min_cost = cost
        if auto_os is None:
            raise RuntimeError("No available upload line passed probe")
        auto_os['cost'] = min_cost
        return auto_os

    def upload_file(self, filepath: str, lines='AUTO', tasks=3):
        """上传本地视频文件,返回视频信息dict
        b站目前支持4种上传线路upos, kodo, gcs, bos
        gcs: {"os":"gcs","query":"bucket=bvcupcdngcsus&probe_version=20221109",
        "probe_url":"//storage.googleapis.com/bvcupcdngcsus/OK"},
        bos: {"os":"bos","query":"bucket=bvcupcdnboshb&probe_version=20221109",
        "probe_url":"??"}
        """
        preferred_upos_cdn = None
        if not self._auto_os:
            if lines in {'bda2', 'cs-bda2'}:
                self._auto_os = {"os": "upos", "query": "upcdn=bda2&probe_version=20221109",
                                 "probe_url": "//upos-cs-upcdnbda2.bilivideo.com/OK"}
                preferred_upos_cdn = 'bda2'
            elif lines == 'bldsa':
                self._auto_os = {"os": "upos", "query": "upcdn=bldsa&probe_version=20221109",
                                 "probe_url": "//upos-cs-upcdnbldsa.bilivideo.com/OK"}
                preferred_upos_cdn = 'bldsa'
            elif lines == 'tx':
                self._auto_os = {"os": "upos", "query": "upcdn=tx&probe_version=20221109",
                                 "probe_url": "//upos-cs-upcdntx.bilivideo.com/OK"}
                preferred_upos_cdn = 'tx'
            elif lines == 'txa':
                self._auto_os = {"os": "upos", "query": "upcdn=txa&probe_version=20221109",
                                 "probe_url": "//upos-cs-upcdntxa.bilivideo.com/OK"}
                preferred_upos_cdn = 'txa'
            elif lines == 'alia':
                self._auto_os = {"os": "upos", "query": "upcdn=alia&probe_version=20221109",
                                 "probe_url": "//upos-cs-upcdnalia.bilivideo.com/OK"}
                preferred_upos_cdn = 'alia'
            elif lines == 'estx':
                self._auto_os = {"os": "upos",
                                 "query": "probe_version=20250923&upcdn=estx&zone=cs",
                                 "probe_url": "//e17962d5cstx.esheep.com/OK"}
            elif lines == 'akbd':
                self._auto_os = {"os": "upos",
                                 "query": "probe_version=20250923&upcdn=akbd&zone=cs",
                                 "probe_url": "//bb27c891csbd.aikobo.cn/OK"}
            else:
                self._auto_os = self.probe()
            logger.info(f"线路选择 => {self._auto_os['os']}: {self._auto_os['query']}. time: {self._auto_os.get('cost')}")
        if self._auto_os['os'] == 'upos':
            upload = self.upos
        # elif self._auto_os['os'] == 'cos':
        #     upload = self.cos
        # elif self._auto_os['os'] == 'cos-internal':
        #     upload = lambda *args, **kwargs: self.cos(*args, **kwargs, internal=True)
        # elif self._auto_os['os'] == 'kodo':
        #     upload = self.kodo
        else:
            logger.error(f"NoSearch:{self._auto_os['os']}")
            raise NotImplementedError(self._auto_os['os'])
        logger.info(f"os: {self._auto_os['os']}")
        total_size = os.path.getsize(filepath)
        with open(filepath, 'rb') as f:
            query = {
                'r': self._auto_os['os'] if self._auto_os['os'] != 'cos-internal' else 'cos',
                'profile': 'ugcupos/bup' if 'upos' == self._auto_os['os'] else "ugcupos/bupfetch",
                'ssl': 0,
                'version': '2.8.12',
                'build': 2081200,
                'name': f.name,
                'size': total_size,
            }
            resp = self.__session.get(
                f"https://member.bilibili.com/preupload?{self._auto_os['query']}", params=query,
                timeout=5)
            ret = resp.json()
            logger.debug(
                "preupload response accepted: storage=%s chunk_size=%s",
                self._auto_os['os'],
                ret.get('chunk_size'),
            )
            if preferred_upos_cdn:
                original_endpoint: str = ret['endpoint']
                if re.match(r'//upos-(sz|cs)-upcdnbda2\.bilivideo\.com', original_endpoint):
                    if preferred_upos_cdn in {'bda2', 'bldsa', 'tx', 'txa', 'alia'}:
                        logger.debug(f"Preferred UpOS CDN: {preferred_upos_cdn}")
                        new_endpoint = re.sub(r'upcdnbda2', f'upcdn{preferred_upos_cdn}', original_endpoint)
                        logger.debug(f"{original_endpoint} => {new_endpoint}")
                        ret['endpoint'] = new_endpoint
                    else:
                        logger.error(f"Unrecognized preferred_upos_cdn: {preferred_upos_cdn}")
                else:
                    logger.warning(f"Assigned UpOS endpoint {original_endpoint} was never seen before, something else might have changed, so will not modify it")
            return asyncio.run(upload(f, total_size, ret, tasks=tasks))

    async def cos(self, file, total_size, ret, chunk_size=10485760, tasks=3, internal=False):
        filename = file.name
        url = ret["url"]
        if internal:
            url = url.replace("cos.accelerate", "cos-internal.ap-shanghai")
        biz_id = ret["biz_id"]
        post_headers = {
            "Authorization": ret["post_auth"],
        }
        put_headers = {
            "Authorization": ret["put_auth"],
        }

        initiate_multipart_upload_result = ET.fromstring(self.__session.post(f'{url}?uploads&output=json', timeout=5,
                                                                             headers=post_headers).content)
        upload_id = initiate_multipart_upload_result.find('UploadId').text
        # 开始上传
        parts = []  # 分块信息
        chunks = math.ceil(total_size / chunk_size)  # 获取分块数量

        async def upload_chunk(session, chunks_data, params):
            async with session.put(url, params=params, raise_for_status=True,
                                   data=chunks_data, headers=put_headers) as r:
                end = time.perf_counter() - start
                parts.append({"Part": {"PartNumber": params['chunk'] + 1, "ETag": r.headers['Etag']}})
                sys.stdout.write(f"\r{params['end'] / 1000 / 1000 / end:.2f}MB/s "
                                 f"=> {params['partNumber'] / chunks:.1%}")

        start = time.perf_counter()
        await self._upload({
            'uploadId': upload_id,
            'chunks': chunks,
            'total': total_size
        }, file, chunk_size, upload_chunk, tasks=tasks)
        cost = time.perf_counter() - start
        fetch_headers = {
            "X-Upos-Fetch-Source": ret["fetch_headers"]["X-Upos-Fetch-Source"],
            "X-Upos-Auth": ret["fetch_headers"]["X-Upos-Auth"],
            "Fetch-Header-Authorization": ret["fetch_headers"]["Fetch-Header-Authorization"]
        }
        parts = sorted(parts, key=lambda x: x['Part']['PartNumber'])
        complete_multipart_upload = ET.Element('CompleteMultipartUpload')
        for part in parts:
            part_et = ET.SubElement(complete_multipart_upload, 'Part')
            part_number = ET.SubElement(part_et, 'PartNumber')
            part_number.text = str(part['Part']['PartNumber'])
            e_tag = ET.SubElement(part_et, 'ETag')
            e_tag.text = part['Part']['ETag']
        xml = ET.tostring(complete_multipart_upload)
        ii = 0
        while ii <= 3:
            try:
                res = self.__session.post(url, params={'uploadId': upload_id}, data=xml, headers=post_headers,
                                          timeout=15)
                if res.status_code == 200:
                    break
                raise IOError(f"merge request failed with HTTP {res.status_code}")
            except IOError:
                ii += 1
                if ii > 3:
                    raise
                logger.info("请求合并分片出现问题，尝试重连，次数：" + str(ii))
                await asyncio.sleep(15)
        ii = 0
        while ii <= 3:
            try:
                res = self.__session.post("https:" + ret["fetch_url"], headers=fetch_headers, timeout=15).json()
                if res.get('OK') == 1:
                    logger.info(f'{filename} uploaded >> {total_size / 1000 / 1000 / cost:.2f}MB/s')
                    return {"title": splitext(os.path.basename(filename))[0], "filename": ret["bili_filename"], "desc": ""}
                raise IOError(f"fetch failed: {_safe_response_status(res)}")
            except IOError:
                ii += 1
                if ii > 3:
                    raise
                logger.info("上传出现问题，尝试重连，次数：" + str(ii))
                await asyncio.sleep(15)

    async def kodo(self, file, total_size, ret, chunk_size=4194304, tasks=3):
        filename = file.name
        bili_filename = ret['bili_filename']
        key = ret['key']
        endpoint = f"https:{ret['endpoint']}"
        token = ret['uptoken']
        fetch_url = ret['fetch_url']
        fetch_headers = ret['fetch_headers']
        url = f'{endpoint}/mkblk'
        headers = {
            'Authorization': f"UpToken {token}",
        }
        # 开始上传
        parts = []  # 分块信息
        chunks = math.ceil(total_size / chunk_size)  # 获取分块数量

        async def upload_chunk(session, chunks_data, params):
            async with session.post(f'{url}/{len(chunks_data)}',
                                    data=chunks_data, headers=headers) as response:
                end = time.perf_counter() - start
                ctx = await response.json()
                parts.append({"index": params['chunk'], "ctx": ctx['ctx']})
                sys.stdout.write(f"\r{params['end'] / 1000 / 1000 / end:.2f}MB/s "
                                 f"=> {params['partNumber'] / chunks:.1%}")

        start = time.perf_counter()
        await self._upload({}, file, chunk_size, upload_chunk, tasks=tasks)
        cost = time.perf_counter() - start

        logger.info(f'{filename} uploaded >> {total_size / 1000 / 1000 / cost:.2f}MB/s')
        parts.sort(key=lambda x: x['index'])
        self.__session.post(f"{endpoint}/mkfile/{total_size}/key/{base64.urlsafe_b64encode(key.encode()).decode()}",
                            data=','.join(map(lambda x: x['ctx'], parts)), headers=headers, timeout=10)
        r = self.__session.post(f"https:{fetch_url}", headers=fetch_headers, timeout=5).json()
        if r["OK"] != 1:
            raise RuntimeError(f"Kodo fetch failed: {_safe_response_status(r)}")
        return {"title": splitext(os.path.basename(filename))[0], "filename": bili_filename, "desc": ""}

    async def upos(self, file, total_size, ret, tasks=3):
        filename = file.name
        chunk_size = ret['chunk_size']
        auth = ret["auth"]
        endpoint = ret["endpoint"]
        biz_id = ret["biz_id"]
        upos_uri = ret["upos_uri"]
        url = f"https:{endpoint}/{upos_uri.replace('upos://', '')}"  # 视频上传路径
        headers = {
            "X-Upos-Auth": auth
        }
        # 向上传地址申请上传，得到上传id等信息
        upload_id = self.__session.post(f'{url}?uploads&output=json', timeout=15,
                                        headers=headers).json()["upload_id"]
        # 开始上传
        parts = []  # 分块信息
        chunks = math.ceil(total_size / chunk_size)  # 获取分块数量

        async def upload_chunk(session, chunks_data, params):
            async with session.put(url, params=params, raise_for_status=True,
                                   data=chunks_data, headers=headers):
                end = time.perf_counter() - start
                parts.append({"partNumber": params['chunk'] + 1, "eTag": "etag"})
                sys.stdout.write(f"\r{params['end'] / 1000 / 1000 / end:.2f}MB/s "
                                 f"=> {params['partNumber'] / chunks:.1%}")

        start = time.perf_counter()
        await self._upload({
            'uploadId': upload_id,
            'chunks': chunks,
            'total': total_size
        }, file, chunk_size, upload_chunk, tasks=tasks)
        cost = time.perf_counter() - start
        parts.sort(key=lambda x: x['partNumber'])
        p = {
            'name': filename,
            'uploadId': upload_id,
            'biz_id': biz_id,
            'output': 'json',
            'profile': 'ugcupos/bup'
        }
        attempt = 0
        while attempt <= 5:  # 一旦放弃就会丢失前面所有的进度，多试几次吧
            try:
                r = self.__session.post(url, params=p, json={"parts": parts}, headers=headers, timeout=15).json()
                if r.get('OK') == 1:
                    logger.info(f'{filename} uploaded >> {total_size / 1000 / 1000 / cost:.2f}MB/s')
                    return {"title": splitext(os.path.basename(filename))[0], "filename": splitext(basename(upos_uri))[0], "desc": ""}
                raise IOError(f"UPOS merge failed: {_safe_response_status(r)}")
            except IOError:
                attempt += 1
                if attempt > 5:
                    raise
                logger.info(f"请求合并分片时出现问题，尝试重连，次数：" + str(attempt))
                await asyncio.sleep(15)

    @staticmethod
    async def _upload(params, file, chunk_size, afunc, tasks=3):
        if tasks < 1 or chunk_size < 1:
            raise ValueError("tasks and chunk_size must be positive")
        params['chunk'] = -1

        async def upload_chunk():
            while True:
                chunks_data = file.read(chunk_size)
                if not chunks_data:
                    return
                params['chunk'] += 1
                params['size'] = len(chunks_data)
                params['partNumber'] = params['chunk'] + 1
                params['start'] = params['chunk'] * chunk_size
                params['end'] = params['start'] + params['size']
                clone = params.copy()
                for i in range(10):
                    try:
                        await afunc(session, chunks_data, clone)
                        break
                    except (asyncio.TimeoutError, aiohttp.ClientError) as error:
                        logger.error(
                            "retry chunk%s >> %s (%s)",
                            clone['chunk'],
                            i + 1,
                            type(error).__name__,
                        )
                        if i == 9:
                            raise RuntimeError(f"chunk {clone['chunk']} failed after 10 attempts") from error

        async with aiohttp.ClientSession() as session:
            await asyncio.gather(*[upload_chunk() for _ in range(tasks)])

    def submit(self, submit_api: Optional[str] = 'web'):
        if not self.video.title:
            self.video.title = self.video.videos[0]["title"]
        self.__session.get('https://member.bilibili.com/x/geetest/pre/add', timeout=5)

        if submit_api is None:
            total_info = self.__session.get('https://api.bilibili.com/x/space/myinfo', timeout=15).json()
            if total_info.get('data') is None:
                logger.error("用户信息接口未返回 data: %s", _safe_response_status(total_info))
            total_info = total_info.get('data')
            if total_info['level'] > 3 and total_info['follower'] > 1000:
                user_weight = 2
            else:
                user_weight = 1
            logger.info(f'用户权重: {user_weight}')
            submit_api = 'web'
        ret = None
        if submit_api == 'web':
            ret = self.submit_web()
            if ret["code"] != 0:
                logger.error("网页端接口提交失败: %s", _safe_response_status(ret))
                raise RuntimeError(f"网页端接口提交失败: {_safe_response_status(ret)}")
        if not ret:
            raise Exception(f'不存在的选项：{submit_api}')
        return ret

    def submit_web(self):
        logger.info('使用网页端api提交')
        post_data = asdict(self.video)
        if post_data.get('tid_v2') is None:
            post_data.pop('tid_v2', None)
        return self.__session.post(f'https://member.bilibili.com/x/vu/web/add?csrf={self.__bili_jct}', timeout=5,
                                   json=post_data).json()

    def submit_client(self):
        logger.info('使用客户端api端提交')
        if not self.access_token:
            if self.account is None:
                raise RuntimeError("Access token is required, but account and access_token does not exist!")
            self.login_by_password(**self.account)
            self.store()
        for attempt in range(2):
            post_data = asdict(self.video)
            if post_data.get('tid_v2') is None:
                post_data.pop('tid_v2', None)
            ret = self.__session.post(f'https://member.bilibili.com/x/vu/client/add?access_key={self.access_token}',
                                      timeout=5, json=post_data).json()
            if ret['code'] == -101 and attempt == 0:
                logger.info("客户端登录状态失效，正在刷新凭据: %s", _safe_response_status(ret))
                if self.account is None:
                    raise RuntimeError("Access token expired and no account is available to refresh it")
                self.login_by_password(**self.account)
                self.store()
                continue
            return ret

    def cover_up(self, img: str):
        """
        :param img: img path or stream
        :return: img URL
        """
        from PIL import Image
        from io import BytesIO

        with Image.open(img) as im:
            # 宽和高,需要16：10
            xsize, ysize = im.size
            if xsize / ysize > 1.6:
                delta = xsize - ysize * 1.6
                region = im.crop((delta / 2, 0, xsize - delta / 2, ysize))
            else:
                delta = ysize - xsize * 10 / 16
                region = im.crop((0, delta / 2, xsize, ysize - delta / 2))
            buffered = BytesIO()
            region.save(buffered, format=im.format)
        r = self.__session.post(
            url='https://member.bilibili.com/x/vu/web/cover/up',
            data={
                'cover': b'data:image/jpeg;base64,' + (base64.b64encode(buffered.getvalue())),
                'csrf': self.__bili_jct
            }, timeout=30
        )
        buffered.close()
        res = r.json()
        if res.get('data') is None:
            raise RuntimeError(f"cover upload failed: {_safe_response_status(res)}")
        return res['data']['url']

    def get_tags(self, upvideo, typeid="", desc="", cover="", groupid=1, vfea=""):
        """
        上传视频后获得推荐标签
        :param vfea:
        :param groupid:
        :param typeid:
        :param desc:
        :param cover:
        :param upvideo:
        :return: 返回官方推荐的tag
        """
        url = f'https://member.bilibili.com/x/web/archive/tags?' \
              f'typeid={typeid}&title={quote(upvideo["title"])}&filename=filename&desc={desc}&cover={cover}' \
              f'&groupid={groupid}&vfea={vfea}'
        return self.__session.get(url=url, timeout=5).json()

    # ==================== 合集（SEASON）管理 ====================
    #
    # B站"新版合集"（SEASON 类型）的管理接口，支持：
    #   - 列出用户的所有合集
    #   - 查看合集内的视频列表
    #   - 将视频添加到合集
    #   - 从合集中移除视频
    #   - 对合集内视频重新排序
    #
    # 核心概念：
    #   season_id  - 合集ID，从创作中心合集管理页面的URL或 list_seasons() 获取
    #   section_id - 合集下的"分区"ID，每个合集至少有一个默认分区，
    #                通过 list_seasons() 返回的 sections.sections[0].id 获取
    #   episode_id - 视频在合集中的内部ID（不是 aid），
    #                通过 get_season_section() 返回的 episodes[i]['id'] 获取
    #
    # 典型流程（上传后添加到合集）：
    #   1. seasons = bili.list_seasons()  # 获取合集列表，找到 season_id 和 section_id
    #   2. info = bili.get_video_info(aid)  # 获取视频的 cid 和 title
    #   3. bili.add_to_season(section_id, [{...}])  # 添加到合集
    def list_seasons(self, pn=1, ps=30):
        """
        获取用户的合集列表

        返回值示例::

            {
                'seasons': [{
                    'season': {'id': 7320255, 'title': '我的合集', ...},
                    'sections': {'sections': [{'id': 8081933, 'title': '正片', ...}]}
                }, ...],
                'page': {'pn': 1, 'ps': 30, 'total': 5}
            }

        获取 section_id 的方式：
        ``data['seasons'][0]['sections']['sections'][0]['id']``

        :param pn: 页码，从1开始
        :param ps: 每页数量，默认30
        :return: 包含 seasons 列表和分页信息的 dict
        """
        r = self.__session.get(
            'https://member.bilibili.com/x2/creative/web/seasons',
            params={'pn': pn, 'ps': ps, 'order': 'mtime', 'sort': 'desc', 'draft': 1},
            timeout=10
        ).json()
        if r['code'] != 0:
            raise RuntimeError(f"list seasons failed: {_safe_response_status(r)}")
        return r['data']

    def get_season_section(self, section_id, sort=''):
        """
        获取合集分区内的视频列表

        返回值中每个 episode 包含::

            {'id': 176218279, 'aid': 12345, 'cid': 67890, 'title': '...', ...}

        其中 ``id`` 是 episode_id（合集内部ID），用于 remove_from_season 和排序。

        :param section_id: 分区ID，通过 list_seasons() 获取
        :param sort: 排序方式，可选 'desc'（降序）
        :return: 包含 section 信息和 episodes 列表的 dict
        """
        params = {'id': section_id}
        if sort:
            params['sort'] = sort
        r = self.__session.get(
            'https://member.bilibili.com/x2/creative/web/season/section',
            params=params, timeout=10
        ).json()
        if r['code'] != 0:
            raise RuntimeError(f"get season section failed: {_safe_response_status(r)}")
        return r['data']

    def get_video_info(self, aid):
        """
        获取视频信息（标题、cid 等），用于添加到合集前获取必要参数

        :param aid: 视频AV号（整数）
        :return: 视频信息 dict，包含 title, pages[0].cid 等
        """
        r = self.__session.get(
            'https://api.bilibili.com/x/web-interface/view',
            params={'aid': aid}, timeout=10
        ).json()
        if r['code'] != 0:
            raise RuntimeError(f"get video info failed: {_safe_response_status(r)}")
        return r['data']

    def add_to_season(self, section_id, episodes):
        """
        将视频添加到合集（新版合集/SEASON）

        添加单个视频的典型用法::

            info = bili.get_video_info(aid)
            bili.add_to_season(section_id, [{
                'aid': aid,
                'cid': info['pages'][0]['cid'],
                'title': info['title'],
                'charging_pay': 0,
            }])

        可一次添加多个视频（传入多个 episode dict）。

        :param section_id: 分区ID，通过 list_seasons() 获取
        :param episodes: 视频列表，每项须含 aid, cid, title, charging_pay
        :return: API 返回的 JSON
        :raises Exception: API 返回 code != 0 时抛出
        """
        r = self.__session.post(
            f'https://member.bilibili.com/x2/creative/web/season/section/episodes/add'
            f'?csrf={self.__bili_jct}',
            json={
                'sectionId': section_id,
                'episodes': episodes,
                'csrf': self.__bili_jct,
            },
            headers={'Content-Type': 'application/json; charset=UTF-8'},
            timeout=10
        ).json()
        if r['code'] != 0:
            raise RuntimeError(f"add to season failed: {_safe_response_status(r)}")
        return r

    def remove_from_season(self, episode_id):
        """
        从合集中移除一个视频

        注意：参数是 episode_id（合集内部ID），不是 aid。
        需要先通过 get_season_section() 获取 episodes 列表，
        找到目标视频的 ``episode['id']`` 字段。

        每次只能移除一个视频，批量移除需要循环调用。

        :param episode_id: 合集内部的 episode ID（不是 aid）
        :return: API 返回的 JSON
        :raises Exception: API 返回 code != 0 时抛出
        """
        r = self.__session.post(
            'https://member.bilibili.com/x2/creative/web/season/section/episode/del',
            data={'id': episode_id, 'csrf': self.__bili_jct},
            timeout=10
        ).json()
        if r['code'] != 0:
            raise RuntimeError(f"remove from season failed: {_safe_response_status(r)}")
        return r

    def sort_season_episodes(self, section_id, season_id, sorts, section_title='正片'):
        """
        对合集内的视频重新排序

        使用示例::

            section = bili.get_season_section(section_id)
            eps = section['episodes']
            # 反转顺序
            sorts = [{'id': ep['id'], 'sort': i+1} for i, ep in enumerate(reversed(eps))]
            bili.sort_season_episodes(section_id, season_id, sorts)

        注意事项：
        - sorts 必须包含合集中的**所有**视频，不能只传部分
        - section_id、season_id、section_title 三个参数缺一不可，否则返回 -400
        - sort 序号从1开始

        :param section_id: 分区ID
        :param season_id: 合集ID
        :param sorts: 排序数组，每项含 id (episode_id) 和 sort (1-indexed 序号)
        :param section_title: 分区标题，默认"正片"
        :return: API 返回的 JSON
        :raises Exception: API 返回 code != 0 时抛出
        """
        r = self.__session.post(
            f'https://member.bilibili.com/x2/creative/web/season/section/edit'
            f'?csrf={self.__bili_jct}',
            json={
                'section': {
                    'id': section_id,
                    'type': 1,
                    'seasonId': season_id,
                    'title': section_title,
                },
                'sorts': sorts,
                'captcha_token': '',
            },
            headers={'Content-Type': 'application/json'},
            timeout=15
        ).json()
        if r['code'] != 0:
            raise RuntimeError(f"sort season episodes failed: {_safe_response_status(r)}")
        return r

    def __enter__(self):
        return self

    def __exit__(self, e_t, e_v, t_b):
        self.close()

    def close(self):
        """Closes all adapters and as such the session"""
        self.__session.close()


@dataclass
class Data:
    """
    cover: 封面图片，可由recovers方法得到视频的帧截图
    """
    copyright: int = 2
    source: str = ''
    tid: int = 21
    tid_v2: Optional[int] = None
    cover: str = ''
    title: str = ''
    desc_format_id: int = 0
    desc: str = ''
    desc_v2: list = field(default_factory=list)
    dynamic: str = ''
    subtitle: dict = field(init=False)
    tag: Union[list, str] = ''
    videos: list = field(default_factory=list)
    dtime: Any = None
    open_subtitle: InitVar[bool] = False

    # interactive: int = 0
    # no_reprint: int 1
    # charging_pay: int 1

    def __post_init__(self, open_subtitle):
        self.subtitle = {"open": int(open_subtitle), "lan": ""}
        if self.dtime and self.dtime - int(time.time()) <= 14400:
            self.dtime = None
        if isinstance(self.tag, list):
            self.tag = ','.join(self.tag)

    def delay_time(self, dtime: int):
        """设置延时发布时间，距离提交大于2小时，格式为10位时间戳"""
        if dtime - int(time.time()) > 7200:
            self.dtime = dtime

    def set_tag(self, tag: list):
        """设置标签，tag为数组"""
        self.tag = ','.join(tag)

    def append(self, video):
        self.videos.append(video)
