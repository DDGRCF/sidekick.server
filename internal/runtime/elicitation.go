package runtime

import (
	"encoding/json"
	"fmt"
	"math"
	"sort"
	"strconv"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type formField struct {
	Type, Title, Description string
	Enum, EnumNames          []string
	OneOf, AnyOf             []struct{ Const, Title string }
	Items                    *formField
}

type inputForm struct {
	Properties map[string]formField
	Required   []string
}

func parseInputForm(id string, params json.RawMessage) (*sidekickv1.RuntimeRequest, *inputForm) {
	var p struct {
		Mode, Message, ServerName string
		RequestedSchema           inputForm
	}
	if json.Unmarshal(params, &p) != nil || (p.Mode != "" && p.Mode != "form" && p.Mode != "openai/form" && p.Mode != "openaiForm") {
		return nil, nil
	}
	f := &p.RequestedSchema
	if f.Properties == nil {
		f.Properties = map[string]formField{"response": {Type: "string", Title: chooseNonEmpty(p.Message, "请补充信息")}}
	}
	keys := make([]string, 0, len(f.Properties))
	for k := range f.Properties {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	req := &sidekickv1.RuntimeRequest{RequestId: id, Kind: sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT, Title: chooseNonEmpty(p.Message, "需要你的输入"), Dismissible: true}
	for _, k := range keys {
		field := f.Properties[k]
		q := &sidekickv1.RuntimeQuestion{Id: k, Header: p.ServerName, Question: chooseNonEmpty(field.Title, chooseNonEmpty(field.Description, k))}
		switch field.Type {
		case "array":
			if field.Items == nil || (field.Items.Type != "string" && len(field.Items.AnyOf) == 0) {
				return nil, nil
			}
			q.MultiSelect = true
			field = *field.Items
		case "boolean":
			q.Options = []*sidekickv1.RuntimeRequestOption{{Id: "true", Label: "是"}, {Id: "false", Label: "否"}}
		case "string", "integer", "number":
		default:
			return nil, nil
		}
		for i, v := range field.Enum {
			label := v
			if i < len(field.EnumNames) {
				label = chooseNonEmpty(field.EnumNames[i], v)
			}
			q.Options = append(q.Options, &sidekickv1.RuntimeRequestOption{Id: v, Label: label})
		}
		for _, choice := range append(field.OneOf, field.AnyOf...) {
			q.Options = append(q.Options, &sidekickv1.RuntimeRequestOption{Id: choice.Const, Label: chooseNonEmpty(choice.Title, choice.Const)})
		}
		if q.MultiSelect && len(q.Options) == 0 {
			return nil, nil
		}
		q.AllowCustomAnswer = len(q.Options) == 0
		req.Questions = append(req.Questions, q)
	}
	if len(req.Questions) == 0 {
		return nil, nil
	}
	return req, f
}

func (f *inputForm) result(req *sidekickv1.RespondRuntimeRequest) (map[string]any, error) {
	if req.Cancelled {
		return map[string]any{"action": "cancel"}, nil
	}
	content := map[string]any{}
	for _, a := range req.Answers {
		field, ok := f.Properties[a.QuestionId]
		if !ok {
			return nil, fmt.Errorf("未知问题 %s", a.QuestionId)
		}
		vals := a.SelectedValues
		if v := strings.TrimSpace(a.CustomText); v != "" {
			vals = []string{v}
		}
		if len(vals) == 0 {
			continue
		}
		var value any = vals[0]
		var err error
		switch field.Type {
		case "array":
			value = vals
		case "integer":
			value, err = strconv.ParseInt(vals[0], 10, 64)
		case "number":
			var n float64
			n, err = strconv.ParseFloat(vals[0], 64)
			if math.IsInf(n, 0) || math.IsNaN(n) {
				return nil, fmt.Errorf("请填写有效数字")
			}
			value = n
		case "boolean":
			value, err = strconv.ParseBool(vals[0])
		}
		if err != nil {
			return nil, fmt.Errorf("请检查 %s 的输入格式", a.QuestionId)
		}
		content[a.QuestionId] = value
	}
	if len(content) == 0 && f.Properties["response"].Type == "string" && strings.TrimSpace(req.Feedback) != "" {
		content["response"] = strings.TrimSpace(req.Feedback)
	}
	for _, k := range f.Required {
		if _, ok := content[k]; !ok {
			return nil, fmt.Errorf("请回答必填问题 %s", k)
		}
	}
	return map[string]any{"action": "accept", "content": content}, nil
}
