"""Read-only CYBOS/CREON bridge: 32-bit Python + pywin32, JSON over stdio.
No listener, HTTP port, login password, or order operation. Account access is read-only.
COM is used on a single STA thread and its event loop is pumped continually.
"""
import json, sys, struct, queue, threading, time, datetime, re

commands = queue.Queue()
def write(value):
    print(json.dumps(value, ensure_ascii=False), flush=True)
def input_loop():
    for line in sys.stdin:
        try:
            if len(line) > 16384:
                continue
            commands.put(json.loads(line))
        except (ValueError, TypeError):
            continue
    commands.put(None)

def code(value):
    if not isinstance(value, str) or not re.fullmatch(r'\d[0-9A-Z]{5}', value):
        raise ValueError('국내 주식 6자리 코드를 확인하세요.')
    return 'A' + value

def iso(date, clock='000000', close_minute=False):
    dt = datetime.datetime.strptime(str(date) + str(clock).zfill(6), '%Y%m%d%H%M%S')
    return dt.replace(tzinfo=datetime.timezone(datetime.timedelta(hours=9))).isoformat()

def main():
    if struct.calcsize('P') != 4:
        raise RuntimeError('대신증권은 32비트 Python으로 실행해야 합니다.')
    import pythoncom
    import win32com.client
    pythoncom.CoInitialize()
    cybos = win32com.client.Dispatch('CpUtil.CpCybos')
    subscriptions = []
    charts = {}
    threading.Thread(target=input_loop, daemon=True).start()

    def connected():
        if not cybos.IsConnect:
            raise RuntimeError('CYBOS/CREON Plus에 먼저 로그인하세요.')

    def block(obj, limit=1):
        connected()
        if cybos.GetLimitRemainCount(limit) <= 0:
            until = time.monotonic() + max(cybos.LimitRequestRemainTime / 1000, .1)
            while time.monotonic() < until:
                pythoncom.PumpWaitingMessages()
                time.sleep(.01)
        obj.BlockRequest()
        if obj.GetDibStatus() != 0:
            raise RuntimeError('대신 조회 실패: ' + str(obj.GetDibMsg1())[:180])

    class TradeEvent:
        def OnReceived(self):
            obj = self.obj
            if obj.GetHeaderValue(19) not in (ord('2'), '2'):
                return
            try:
                write({'event':'trade', 'data':{
                    'symbol':str(obj.GetHeaderValue(0))[1:],
                    'price':float(obj.GetHeaderValue(13)),
                    'volume':abs(int(obj.GetHeaderValue(17))),
                    'timestamp':iso(datetime.datetime.now().strftime('%Y%m%d'), str(obj.GetHeaderValue(18)).zfill(6))}})
            except (ValueError, TypeError):
                return

    def candles(req):
        symbol = req['symbol']; code(symbol)
        interval = req['interval']; minute = interval == '1m'
        if interval not in ('1m', '1d'):
            raise ValueError('봉 주기를 확인하세요.')
        before = datetime.datetime.fromisoformat(req['before'].replace('Z','+00:00')) if req.get('before') else None
        key = (symbol, interval, req.get('adjusted', True))
        cursor = charts.get(key)
        if not cursor or not before or cursor['next'] != req.get('before'):
            obj = win32com.client.Dispatch('CpSysDib.StockChart')
            obj.SetInputValue(0, code(symbol)); obj.SetInputValue(1, ord('2'))
            obj.SetInputValue(4, 2000); obj.SetInputValue(5, [0,1,2,3,4,5,8])
            obj.SetInputValue(6, ord('m' if minute else 'D')); obj.SetInputValue(7, 1)
            obj.SetInputValue(9, ord('1' if req.get('adjusted',True) else '0'))
            obj.SetInputValue(10, ord('1')); obj.SetInputValue(12, ord('K'))
            cursor = {'obj':obj, 'next':None}; charts[key] = cursor
        obj = cursor['obj']; rows = []
        for _ in range(20):
            block(obj)
            for i in range(obj.GetHeaderValue(3)):
                date = obj.GetDataValue(0,i); clock = str(obj.GetDataValue(1,i)).zfill(4)+'00' if minute else '000000'
                stamp = iso(date,clock)
                if before and datetime.datetime.fromisoformat(stamp) > before:
                    continue
                rows.append(dict(timestamp=stamp,openPrice=str(obj.GetDataValue(2,i)),highPrice=str(obj.GetDataValue(3,i)),lowPrice=str(obj.GetDataValue(4,i)),closePrice=str(obj.GetDataValue(5,i)),volume=str(obj.GetDataValue(6,i)),currency='KRW'))
            if rows or not obj.Continue:
                break
        if not rows and obj.Continue:
            raise RuntimeError('대신 과거 페이지 탐색 한도를 넘었습니다. 더 최근 구간부터 조회하세요.')
        rows.sort(key=lambda r:r['timestamp'])
        next_before = (datetime.datetime.fromisoformat(rows[0]['timestamp'])-datetime.timedelta(milliseconds=1)).isoformat() if rows and obj.Continue else None
        cursor['next'] = next_before
        if len(charts)>30:
            charts.pop(next(iter(charts)))
        return {'candles':rows,'nextBefore':next_before}

    def flow(req):
        obj = win32com.client.Dispatch('CpSysDib.CpSvr7254')
        obj.SetInputValue(0,code(req['symbol']));obj.SetInputValue(1,6)
        obj.SetInputValue(4,ord('0'));obj.SetInputValue(5,0);obj.SetInputValue(6,ord('1'));obj.SetInputValue(7,ord('K'))
        block(obj);rows=[]
        for i in range(obj.GetHeaderValue(1)):
            raw=str(obj.GetDataValue(0,i));confirmed=obj.GetDataValue(18,i) in (ord('1'),'1')
            date=raw if re.fullmatch(r'\d{8}',raw) else datetime.datetime.now().strftime('%Y%m%d')
            rows.append({'date':date,'individual':int(obj.GetDataValue(1,i)),'foreign':int(obj.GetDataValue(2,i)),'institution':int(obj.GetDataValue(3,i)),'estimated':not confirmed,'sourceTime':raw if len(raw)!=8 else ''})
        return {'rows':rows,'source':'CpSvr7254','mode':req.get('mode','daily'),'note':'KRX 투자주체별 순매수 · 확정치 여부와 장중 잠정 시간을 함께 표시합니다.'}

    def accounts():
        trade = win32com.client.Dispatch('CpTrade.CpTdUtil')
        if trade.TradeInit(0) != 0:
            raise RuntimeError('대신 계좌 조회 초기화 실패. 로그인과 계좌 권한을 확인하세요.')
        result = []
        for acct in trade.AccountNumber:
            for goods in trade.GoodsList(acct, 1):
                obj = win32com.client.Dispatch('CpTrade.CpTd6033')
                obj.SetInputValue(0, acct); obj.SetInputValue(1, goods); obj.SetInputValue(2, 50)
                items = []; summary = None
                for page in range(100):
                    block(obj, 0)
                    if summary is None:
                        summary = dict(currency='KRW', purchaseAmount=None, marketValue=float(obj.GetHeaderValue(11)), profitLoss=float(obj.GetHeaderValue(4)), cash=float(obj.GetHeaderValue(9)))
                    for i in range(obj.GetHeaderValue(7)):
                        qty = float(obj.GetDataValue(7, i))
                        items.append(dict(symbol=str(obj.GetDataValue(12,i)).removeprefix('A'), name=str(obj.GetDataValue(0,i)), quantity=qty, purchaseAmount=float(obj.GetDataValue(17,i))*qty, marketValue=float(obj.GetDataValue(9,i)), profitLoss=float(obj.GetDataValue(10,i)), currency='KRW'))
                    if not obj.Continue:
                        break
                else:
                    raise RuntimeError('대신 계좌 연속조회 한도 초과. 일부 잔고는 합산하지 않습니다.')
                summary['purchaseAmount'] = sum(r['purchaseAmount'] for r in items)
                result.append(dict(provider='daishin', accountId=str(acct)+'-'+str(goods), label='대신 · 계좌 '+str(acct)[-4:], items=items, totals=[summary], scope='국내 주식', complete=True, note='예수금은 D+2 기준. 매입금액은 수량×매입단가 합계이며 API 평가금액은 천 원 단위 절사일 수 있습니다.'))
        return result

    try:
        while True:
            pythoncom.PumpWaitingMessages()
            try:
                req=commands.get(timeout=.01)
            except queue.Empty:
                continue
            if req is None:
                break
            try:
                op=req.get('op');connected()
                if op=='status': result={'connected':True}
                elif op=='candles': result=candles(req)
                elif op=='flow': result=flow(req)
                elif op=='accounts': result=accounts()
                elif op=='subscribe':
                    for obj,event in subscriptions: obj.Unsubscribe()
                    subscriptions.clear()
                    for symbol in req.get('symbols',[])[:10]:
                        obj=win32com.client.Dispatch('DsCbo1.StockCur');obj.SetInputValue(0,code(symbol))
                        event=win32com.client.WithEvents(obj,TradeEvent);event.obj=obj
                        obj.Subscribe();subscriptions.append((obj,event))
                    result={'subscribed':len(subscriptions)}
                else: raise ValueError('허용되지 않은 조회 요청입니다.')
                write({'id':req.get('id'),'ok':True,'data':result})
            except Exception as error:
                write({'id':req.get('id'),'ok':False,'error':str(error)[:240]})
    finally:
        for obj,event in subscriptions: obj.Unsubscribe()
        pythoncom.CoUninitialize()

if __name__=='__main__':
    try: main()
    except Exception:
        # Startup details can contain local paths; the desktop supplies a safe message.
        sys.exit(2)
