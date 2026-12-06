package bridge

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"sort"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
)

// BrowseHostDirs lists subdirectories under an allowed host directory (the host
// user's home directory and any already-configured workspace roots).
func (s *Service) BrowseHostDirs(_ context.Context, path string, includeHidden bool) (*sidekickv1.BrowseHostDirsResponse, error) {
	if s == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "service is nil", nil)
	}
	roots, homeResolved, err := s.allowedHostBrowseRoots()
	if err != nil {
		return nil, err
	}
	resolvedDir, err := resolveAllowedHostDir(roots, homeResolved, path)
	if err != nil {
		return nil, err
	}

	raw, err := os.ReadDir(resolvedDir)
	if err != nil {
		if errors.Is(err, os.ErrPermission) {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "permission denied reading directory", err)
		}
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "read directory", err)
	}

	wsList := s.Workspaces()
	wsSet := resolvedWorkspaceSet(wsList, homeResolved)
	dirs := make([]*sidekickv1.HostDirEntry, 0, len(raw))
	for _, d := range raw {
		if len(dirs) >= maxDirEntries {
			break
		}
		name := d.Name()
		if !includeHidden && strings.HasPrefix(name, ".") {
			continue
		}
		entryPath := filepath.Join(resolvedDir, name)
		entryResolved, ok := resolveChildHostDir(roots, entryPath, d.Type()&os.ModeSymlink != 0)
		if !ok {
			continue
		}
		_, isGitErr := os.Stat(filepath.Join(entryResolved, ".git"))
		dirs = append(dirs, &sidekickv1.HostDirEntry{
			Name:        name,
			Path:        entryResolved,
			IsWorkspace: wsSet[entryResolved] || wsSet[filepath.Clean(entryPath)],
			IsGitRepo:   isGitErr == nil,
		})
	}

	sort.Slice(dirs, func(i, j int) bool {
		li := strings.ToLower(dirs[i].Name)
		lj := strings.ToLower(dirs[j].Name)
		if li != lj {
			return li < lj
		}
		return dirs[i].Name < dirs[j].Name
	})

	return &sidekickv1.BrowseHostDirsResponse{
		CurrentPath:    resolvedDir,
		ParentPath:     allowedParentHostDir(roots, resolvedDir),
		HomePath:       homeResolved,
		Dirs:           dirs,
		WorkspacePaths: wsList,
	}, nil
}

// AddWorkspace optionally creates a new subdirectory inside an allowed parent
// and/or registers a host directory in the bridge workspace allowlist.
func (s *Service) AddWorkspace(_ context.Context, deviceID string, req *sidekickv1.AddWorkspaceRequest) (*sidekickv1.AddWorkspaceResponse, error) {
	if s == nil || req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "invalid workspace request", nil)
	}
	roots, homeResolved, err := s.allowedHostBrowseRoots()
	if err != nil {
		s.auditAction(deviceID, "add_workspace", "", 0, "", false, err.Error())
		return nil, err
	}

	folderName := strings.TrimSpace(req.GetFolderName())
	register := req.GetRegisterWorkspace()

	var (
		targetResolved string
		createdDir     bool
	)
	if folderName != "" {
		if err := validateNewFolderName(folderName); err != nil {
			s.auditAction(deviceID, "add_workspace", "", 0, folderName, false, err.Error())
			return nil, err
		}
		parentRaw := strings.TrimSpace(req.GetParentPath())
		if parentRaw == "" {
			err := newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "parent_path is required when creating a folder", nil)
			s.auditAction(deviceID, "add_workspace", "", 0, folderName, false, err.Error())
			return nil, err
		}
		parentResolved, perr := resolveAllowedHostDir(roots, homeResolved, parentRaw)
		if perr != nil {
			s.auditAction(deviceID, "add_workspace", "", 0, parentRaw, false, perr.Error())
			return nil, perr
		}
		candidate := filepath.Join(parentResolved, folderName)
		if merr := os.Mkdir(candidate, 0o755); merr != nil {
			var cerr error
			switch {
			case errors.Is(merr, os.ErrExist):
				cerr = newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "folder already exists", merr)
			case errors.Is(merr, os.ErrPermission):
				cerr = newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "permission denied creating folder", merr)
			default:
				cerr = newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "create folder", merr)
			}
			s.auditAction(deviceID, "add_workspace", "", 0, candidate, false, cerr.Error())
			return nil, cerr
		}
		createdDir = true
		resolved, rerr := filepath.EvalSymlinks(candidate)
		if rerr != nil {
			s.auditAction(deviceID, "add_workspace", "", 0, candidate, false, rerr.Error())
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "resolve created folder", rerr)
		}
		resolved = filepath.Clean(resolved)
		if !isInsideAnyRoot(roots, resolved) {
			err := newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "created folder escapes allowed directories", nil)
			s.auditAction(deviceID, "add_workspace", "", 0, resolved, false, err.Error())
			return nil, err
		}
		targetResolved = resolved
	} else {
		rawPath := strings.TrimSpace(req.GetPath())
		if rawPath == "" {
			err := newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "path or folder_name is required", nil)
			s.auditAction(deviceID, "add_workspace", "", 0, "", false, err.Error())
			return nil, err
		}
		resolved, rerr := resolveAllowedHostDir(roots, homeResolved, rawPath)
		if rerr != nil {
			s.auditAction(deviceID, "add_workspace", "", 0, rawPath, false, rerr.Error())
			return nil, rerr
		}
		targetResolved = resolved
	}

	var added bool
	if register {
		added, err = s.registerWorkspace(targetResolved, homeResolved)
		if err != nil {
			s.auditAction(deviceID, "add_workspace", "", 0, targetResolved, false, err.Error())
			return nil, err
		}
	}

	s.auditAction(deviceID, "add_workspace", "", 0, targetResolved, true, "")
	return &sidekickv1.AddWorkspaceResponse{
		Path:       targetResolved,
		Workspaces: s.protoWorkspaces(),
		Added:      added,
		CreatedDir: createdDir,
	}, nil
}

func (s *Service) registerWorkspace(resolvedDir, homeResolved string) (bool, error) {
	s.wsWriteMu.Lock()
	defer s.wsWriteMu.Unlock()

	current := s.Workspaces()
	targetClean := filepath.Clean(resolvedDir)
	for _, ws := range current {
		if filepath.Clean(ws) == targetClean {
			return false, nil
		}
		exp := expandPathWithHome(ws, homeResolved)
		if exp != "" {
			if wsRes, err := filepath.EvalSymlinks(exp); err == nil && filepath.Clean(wsRes) == targetClean {
				return false, nil
			}
		}
	}

	next := append(append([]string(nil), current...), targetClean)
	if strings.TrimSpace(s.ConfigPath) != "" {
		if err := config.SaveBridgeWorkspaces(s.ConfigPath, next); err != nil {
			return false, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "persist workspace config", err)
		}
	}

	s.cfgMu.Lock()
	s.Cfg.Workspaces = next
	s.cfgMu.Unlock()
	if s.Media != nil {
		s.Media.SetWorkspaces(next)
	}
	return true, nil
}

func (s *Service) allowedHostBrowseRoots() ([]string, string, error) {
	homeFn := s.homeDirFn
	if homeFn == nil {
		homeFn = os.UserHomeDir
	}

	var (
		roots        []string
		seen         = make(map[string]struct{})
		homeResolved string
	)
	addRoot := func(cand string) string {
		if strings.TrimSpace(cand) == "" {
			return ""
		}
		res, err := filepath.EvalSymlinks(cand)
		if err != nil {
			return ""
		}
		res = filepath.Clean(res)
		info, err := os.Stat(res)
		if err != nil || !info.IsDir() {
			return ""
		}
		if _, ok := seen[res]; !ok {
			seen[res] = struct{}{}
			roots = append(roots, res)
		}
		return res
	}

	if rawHome, err := homeFn(); err == nil {
		homeResolved = addRoot(rawHome)
	}
	for _, ws := range s.Workspaces() {
		exp := expandPathWithHome(ws, homeResolved)
		addRoot(exp)
	}
	if len(roots) == 0 {
		return nil, "", newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "no browsable workspace root available", nil)
	}
	return roots, homeResolved, nil
}

func expandPathWithHome(p, homeResolved string) string {
	trimmed := strings.TrimSpace(p)
	if trimmed == "" {
		return ""
	}
	if homeResolved != "" {
		if trimmed == "~" {
			return homeResolved
		}
		if strings.HasPrefix(trimmed, "~/") {
			return filepath.Join(homeResolved, trimmed[2:])
		}
	}
	if exp, err := config.ExpandHome(trimmed); err == nil {
		return exp
	}
	return trimmed
}

func resolveAllowedHostDir(roots []string, homeResolved, rawPath string) (string, error) {
	trimmed := strings.TrimSpace(rawPath)
	if strings.ContainsRune(trimmed, 0) {
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "invalid path", nil)
	}
	if trimmed == "" {
		if homeResolved != "" {
			trimmed = homeResolved
		} else {
			trimmed = roots[0]
		}
	} else {
		trimmed = expandPathWithHome(trimmed, homeResolved)
	}
	if !filepath.IsAbs(trimmed) {
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "path must be absolute", nil)
	}

	resolved, err := filepath.EvalSymlinks(trimmed)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "directory not found", err)
		}
		if errors.Is(err, os.ErrPermission) {
			return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "permission denied resolving directory", err)
		}
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "resolve directory", err)
	}
	resolved = filepath.Clean(resolved)
	if !isInsideAnyRoot(roots, resolved) {
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "directory is outside allowed host roots", nil)
	}
	info, err := os.Stat(resolved)
	if err != nil {
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "directory not found", err)
	}
	if !info.IsDir() {
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "path is not a directory", nil)
	}
	return resolved, nil
}

func resolveChildHostDir(roots []string, entryPath string, isSymlink bool) (string, bool) {
	resolved, err := filepath.EvalSymlinks(entryPath)
	if err != nil {
		return "", false
	}
	resolved = filepath.Clean(resolved)
	if isSymlink && !isInsideAnyRoot(roots, resolved) {
		return "", false
	}
	info, err := os.Stat(resolved)
	if err != nil || !info.IsDir() {
		return "", false
	}
	return resolved, true
}

func isInsideAnyRoot(roots []string, target string) bool {
	for _, root := range roots {
		if isSubpath(root, target) {
			return true
		}
	}
	return false
}

func allowedParentHostDir(roots []string, resolvedDir string) string {
	parent := filepath.Clean(filepath.Dir(resolvedDir))
	if parent == resolvedDir {
		return ""
	}
	if !isInsideAnyRoot(roots, parent) {
		return ""
	}
	return parent
}

func resolvedWorkspaceSet(workspaces []string, homeResolved string) map[string]bool {
	out := make(map[string]bool, len(workspaces))
	for _, ws := range workspaces {
		exp := expandPathWithHome(ws, homeResolved)
		if exp == "" {
			continue
		}
		out[filepath.Clean(exp)] = true
		if res, err := filepath.EvalSymlinks(exp); err == nil {
			out[filepath.Clean(res)] = true
		}
	}
	return out
}

func validateNewFolderName(name string) error {
	if name == "" || name == "." || name == ".." {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "invalid folder name", nil)
	}
	if strings.ContainsAny(name, "/\\\x00") {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "folder name cannot contain path separators", nil)
	}
	return nil
}
