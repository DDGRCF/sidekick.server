package runtime

import (
	"context"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestCodexAsyncQuestions(t *testing.T) {
	const script = `
import json,sys
def emit(**kw): print(json.dumps(kw), flush=True)
for line in sys.stdin:
 msg=json.loads(line)
 method=msg.get('method')
 if method=='initialize':emit(id=msg['id'],result={'userAgent':'test'})
 elif method=='model/list':emit(id=msg['id'],result={'data':[]})
 elif method=='thread/start':emit(id=msg['id'],result={'thread':{'id':'th'},'model':'test'})
 elif method in ['turn/start','turn/steer']:
  text=msg['params']['input'][0]['text']
  if text.startswith('我的回答'):
   assert text=='我的回答：方案：A\n补充：自定义',text
   assert method==('turn/steer' if mode=='active' else 'turn/start')
   emit(id=msg['id'],result={})
   emit(method='turn/completed',params={'turn':{'status':'completed'}})
  else:
   mode=text
   emit(id=msg['id'],result={'turn':{'id':'t'}})
   emit(method='turn/started',params={'turn':{'id':'t'}})
   emit(method='item/completed',params={'item':{'type':'agentMessage','id':'item1','text':'请确认','questions':[{'title':'方案','options':['A','B']},{'title':'补充','options':None}]}})
   if mode!='active':emit(method='turn/completed',params={'turn':{'status':'completed'}})
`
	for _, mode := range []string{"active", "idle", "cancel"} {
		t.Run(mode, func(t *testing.T) {
			mgr := NewManager(t.TempDir(), nil)
			mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"codex": script}))
			defer mgr.CloseAll()
			ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
			defer cancel()
			s, err := mgr.Start(ctx, "codex", t.TempDir(), "", "")
			if err != nil {
				t.Fatal(err)
			}
			ch := s.SubscribeWindow(ctx, 0, 0, false)
			if err := s.SendPrompt(ctx, mode); err != nil {
				t.Fatal(err)
			}
			ev := waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool { return e.Request != nil })
			if mode != "active" {
				waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool { return e.Config != nil && !e.Config.IsRunning })
			}
			replay := waitRuntimeEvent(t, s.SubscribeWindow(ctx, 0, 0, false), 3*time.Second, func(e Event) bool { return e.Request != nil })
			if replay.Request.RequestId != ev.Request.RequestId || len(replay.Request.Questions) != 2 || len(replay.Request.Questions[0].Options) != 2 {
				t.Fatal(replay.Request)
			}
			req := &sidekickv1.RespondRuntimeRequest{RequestId: ev.Request.RequestId, Cancelled: mode == "cancel", Answers: []*sidekickv1.RuntimeAnswer{{QuestionId: "q1", SelectedValues: []string{"A"}}, {QuestionId: "q2", CustomText: "自定义"}}}
			if err := s.RespondRequest(ctx, req); err != nil {
				t.Fatal(err)
			}
			if len(s.PendingRequests()) != 0 || s.RespondRequest(ctx, req) == nil {
				t.Fatal("stale or duplicate answer accepted")
			}
			if mode == "cancel" && len(s.Messages(0, 0)) != 2 {
				t.Fatal("cancel injected an answer")
			}
		})
	}
}
