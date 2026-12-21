;;; agent-doc.el --- agent-doc client on eglot -*- lexical-binding: t; -*-

;; Version: 0.1.0
;; Package-Requires: ((emacs "29.1"))
;; Keywords: tools, convenience
;; URL: https://github.com/btakita/agent-doc

;; This file is not part of GNU Emacs.

;;; Commentary:

;; The bridge-tier Emacs client of `editors/EDITOR-API.md'.
;;
;; The client keeps no CRDT state.  It starts the agent-doc editor bridge
;; (`agent-doc editor-lsp --editor emacs') under eglot for the Markdown
;; buffers of agent-doc projects, and binds the Run, Start and Claim
;; commands to the CLI.  It speaks the `agent-doc/*' extensions of
;; EDITOR-API.md section 3: the caret (`agent-doc/caret'), the queue view
;; (`agent-doc/queueView'), saves on request (`agent-doc/persistCurrent')
;; and the document state (`agent-doc/documentState').  The binary owns
;; every decision; this file only gathers the arguments.
;;
;; Enable it with
;;
;;   (require 'agent-doc)
;;   (agent-doc-global-mode 1)

;;; Code:

(require 'cl-lib)
(require 'eglot)
(require 'jsonrpc)
(require 'project)
(require 'subr-x)
(require 'url-util)

(defgroup agent-doc nil
  "The agent-doc editor bridge under eglot."
  :group 'tools
  :prefix "agent-doc-")

(defcustom agent-doc-binary nil
  "The agent-doc executable.
nil resolves it from the variable `exec-path', then the install directories of
`editors/SPEC.md' section 10."
  :type '(choice (const :tag "Search exec-path" nil) file))

(defcustom agent-doc-major-modes '(markdown-mode gfm-mode markdown-ts-mode)
  "Major modes whose buffers attach the bridge.
A mode derived from one of them attaches too."
  :type '(repeat symbol))

(defcustom agent-doc-progress-idle-seconds 20
  "Stop a command that reports progress after this long without a new phase."
  :type 'number)

(defcustom agent-doc-progress-cap-seconds 180
  "Stop a command that reports progress after this long in all."
  :type 'number)

(defcustom agent-doc-route-wait-for-ready 120
  "Seconds `agent-doc route' waits for the session to become ready on Run."
  :type 'integer)

(defcustom agent-doc-caret-debounce-seconds 0.15
  "Delay before the caret reaches the bridge (`agent-doc/caret')."
  :type 'number)

(defvar agent-doc-command-functions nil
  "Functions called with a plist after each agent-doc CLI action.
The plist has :action, :argv, :code, :stdout, :stderr, :timed-out and
:last-phase.")

(defvar agent-doc-state-functions nil
  "Functions called in a session buffer when its bridge state changes.
Each is called with the state plist of `agent-doc/documentState'.")

(defvar agent-doc-queue-functions nil
  "Functions called with a plist once a queue view is shown or refused.
The plist has :source, and :buffer and :view, or :error.")

(defconst agent-doc--editor-kind "emacs")

(defconst agent-doc--install-dirs
  '("~/bin" "~/.local/bin" "~/.cargo/bin" "/usr/local/bin"))

(defun agent-doc-binary ()
  "The agent-doc executable every command and the bridge run."
  (or agent-doc-binary
      (executable-find "agent-doc")
      (cl-loop for dir in agent-doc--install-dirs
               for path = (expand-file-name "agent-doc" dir)
               when (file-executable-p path) return path)
      "agent-doc"))

(defun agent-doc-client-id ()
  "The editor surface client id (`editors/SPEC.md' section 1b)."
  (format "%s-pid:%d" agent-doc--editor-kind (emacs-pid)))

(defun agent-doc--notify (format-string &rest args)
  (message "agent-doc: %s" (apply #'format format-string args)))

;;;; Documents and project roots.

(defun agent-doc-session-id (&optional buffer)
  "The non-empty `agent_doc_session' of BUFFER's frontmatter, or nil."
  (with-current-buffer (or buffer (current-buffer))
    (save-excursion
      (save-restriction
        (widen)
        (goto-char (point-min))
        (let* ((end (progn (forward-line 200) (point)))
               (lines (split-string (buffer-substring-no-properties
                                     (point-min) end)
                                    "\n")))
          (when (equal (car lines) "---")
            (cl-loop for line in (cdr lines)
                     when (member line '("---" "...")) return nil
                     when (string-match
                           "\\`agent_doc_session:[ \t]*\\(.*?\\)[ \t]*\\'" line)
                     return (let ((value (match-string 1 line)))
                              (when (string-match
                                     "\\`\\([\"']\\)\\(.*\\)\\1\\'" value)
                                (setq value (match-string 2 value)))
                              (unless (string-empty-p value) value)))))))))

(defun agent-doc--within-p (path dir)
  (let ((dir (directory-file-name dir)))
    (or (string= path dir)
        (string-prefix-p (file-name-as-directory dir) path))))

(defun agent-doc-project-root (path)
  "The project root of PATH, as the binary resolves it.
That is the nearest `.agent-doc' ancestor inside the git toplevel, else
the git toplevel, else the file's directory.  Returns (ROOT . MARKED),
where MARKED says whether a `.agent-doc' directory decided it."
  (let* ((dir (file-name-directory path))
         (git (locate-dominating-file dir ".git"))
         (marked (locate-dominating-file dir ".agent-doc"))
         (clean (lambda (d) (directory-file-name (expand-file-name d)))))
    (if (and marked
             (or (not git)
                 (agent-doc--within-p (funcall clean marked) (funcall clean git))))
        (cons (funcall clean marked) t)
      (cons (funcall clean (or git dir)) nil))))

(defun agent-doc--relative (root path)
  (if (and (agent-doc--within-p path root) (not (string= path root)))
      (file-relative-name path root)
    path))

(defun agent-doc--markdown-p ()
  (cl-some (lambda (mode) (provided-mode-derived-p major-mode mode))
           agent-doc-major-modes))

(defun agent-doc--buffer-path (&optional buffer)
  (let ((name (buffer-file-name buffer)))
    (and name (expand-file-name name))))

(defun agent-doc--buffer-root (&optional buffer)
  "The root BUFFER attaches the bridge from, or nil.
Every Markdown buffer of an agent-doc project attaches, so a buffer that
gains a session marker attaches as it is typed; the bridge itself keeps
every buffer without one a strict no-op.  Outside a project only a
session document attaches."
  (with-current-buffer (or buffer (current-buffer))
    (let ((path (agent-doc--buffer-path)))
      (when (and path (agent-doc--markdown-p))
        (let ((root (agent-doc-project-root path)))
          (when (or (cdr root) (agent-doc-session-id))
            (car root)))))))

;; eglot finds a buffer's server by its project.  In eglot's LSP context
;; (`eglot-lsp-context'), an agent-doc buffer's project is its agent-doc
;; root, so every buffer of one root shares one bridge.  Every other
;; project lookup is left alone.
(defun agent-doc--project-find (_dir)
  (when (bound-and-true-p eglot-lsp-context)
    (when-let* ((root (agent-doc--buffer-root)))
      (cons 'transient (file-name-as-directory root)))))

;;;; The bridge.

(defvar agent-doc-global-mode)

(defclass agent-doc-eglot-server (eglot-lsp-server) ()
  :documentation "The agent-doc editor bridge, `agent-doc editor-lsp'.")

(defun agent-doc--server (&optional buffer)
  "The live agent-doc bridge managing BUFFER, if any."
  (with-current-buffer (or buffer (current-buffer))
    (let ((server (ignore-errors (eglot-current-server))))
      (and (cl-typep server 'agent-doc-eglot-server)
           (jsonrpc-running-p server)
           server))))

(defun agent-doc-client (&optional buffer)
  "The bridge client attached to BUFFER, if BUFFER is managed by it."
  (with-current-buffer (or buffer (current-buffer))
    (and (eglot-managed-p) (agent-doc--server))))

(defun agent-doc--managed-modes ()
  (cl-remove-duplicates
   (append (unless (memq major-mode agent-doc-major-modes) (list major-mode))
           agent-doc-major-modes)))

(defun agent-doc--language-ids (modes)
  ;; eglot 1.16 (Emacs 30) pairs each managed mode with a language id;
  ;; eglot 1.12 (Emacs 29) takes one id for all of them.
  (if (fboundp 'eglot--languages)
      (make-list (length modes) "markdown")
    "markdown"))

(defun agent-doc-attach (&optional buffer)
  "Start (or reuse) the bridge for the Markdown BUFFER.
Returns the server, or nil when BUFFER is not for agent-doc."
  (interactive)
  (with-current-buffer (or buffer (current-buffer))
    (when-let* ((root (agent-doc--buffer-root)))
      (or (agent-doc--server)
          (let* ((default-directory (file-name-as-directory root))
                 (modes (agent-doc--managed-modes)))
            (eglot modes
                   (cons 'transient default-directory)
                   'agent-doc-eglot-server
                   (list (agent-doc-binary) "editor-lsp"
                         "--editor" agent-doc--editor-kind)
                   (agent-doc--language-ids modes))
            (agent-doc--server))))))

(defun agent-doc--maybe-attach ()
  (when (and agent-doc-global-mode
             (not (agent-doc--server))
             (agent-doc--buffer-root))
    (condition-case err
        (agent-doc-attach)
      (error (agent-doc--notify "could not start the bridge: %s"
                                (error-message-string err))))))

(defun agent-doc--serves (server extension)
  "Whether SERVER serves the `agent-doc/*' EXTENSION (a keyword)."
  (and server
       (eq t (plist-get (plist-get (plist-get (eglot--capabilities server)
                                              :experimental)
                                   :agentDoc)
                        extension))))

(cl-defmethod eglot-client-capabilities ((_server agent-doc-eglot-server))
  "Offer the bridge-to-editor `agent-doc/*' messages this client handles."
  (let ((capabilities (copy-sequence (cl-call-next-method))))
    (plist-put capabilities :experimental
               (list :agentDoc (list :persistCurrent t :documentState t)))))

(defun agent-doc--version ()
  "The version eglot last reported for the current buffer."
  (plist-get (eglot--VersionedTextDocumentIdentifier) :version))

(defun agent-doc--uri ()
  (plist-get (eglot--TextDocumentIdentifier) :uri))

(defun agent-doc-flush (&optional buffer)
  "Send BUFFER's pending changes to the bridge now.
eglot sends them once Emacs is idle; a delivery, a caret or a queue
view must name text the bridge already has."
  (with-current-buffer (or buffer (current-buffer))
    (when (and (bound-and-true-p eglot--managed-mode) eglot--recent-changes)
      (when eglot--change-idle-timer
        (cancel-timer eglot--change-idle-timer)
        (setq eglot--change-idle-timer nil))
      (eglot--signal-textDocument/didChange))))

(defun agent-doc--uri-to-path (uri)
  (cond ((fboundp 'eglot-uri-to-path) (eglot-uri-to-path uri))
        ((fboundp 'eglot--uri-to-path) (eglot--uri-to-path uri))
        ((string-prefix-p "file://" uri)
         (decode-coding-string (url-unhex-string (substring uri 7)) 'utf-8))))

(defun agent-doc--uri-buffer (server uri)
  "The buffer SERVER knows as URI, or nil."
  (or (cl-find-if (lambda (buffer)
                    (and (buffer-live-p buffer)
                         (with-current-buffer buffer
                           (equal (agent-doc--uri) uri))))
                  (eglot--managed-buffers server))
      (let ((path (agent-doc--uri-to-path uri)))
        (and path (find-buffer-visiting path)))))

(defun agent-doc--lsp-position (pos)
  "POS as an LSP position in the negotiated encoding."
  (save-excursion
    (save-restriction
      (widen)
      (goto-char pos)
      (list :line (1- (line-number-at-pos pos t))
            :character (funcall eglot-current-linepos-function)))))

(defun agent-doc--point (position)
  "The buffer position of the LSP POSITION."
  (save-excursion
    (save-restriction
      (widen)
      (goto-char (point-min))
      (if (/= 0 (forward-line (plist-get position :line)))
          (point-max)
        (funcall eglot-move-to-linepos-function (plist-get position :character))
        (point)))))

;; `workspace/applyEdit' (EDITOR-API.md section 3.2).  The client:
;; - refuses a versioned edit the buffer has moved past, after sending the
;;   changes eglot has not sent yet, so an edit made against text the
;;   bridge has not seen is refused too, and the bridge projects it again
;;   from the buffer the editor now shows;
;; - applies each edit as one undo step, keeping every caret that is
;;   outside the edit on its character, without selecting, showing or
;;   scrolling anything;
;; - sends the echo at once, as its own `didChange', so it is never merged
;;   with typing.
(cl-defmethod eglot-handle-request
  ((server agent-doc-eglot-server) (_method (eql workspace/applyEdit))
   &key edit &allow-other-keys)
  "Apply the bridge's EDIT to the buffers of SERVER."
  (agent-doc--apply-workspace-edit server edit))

(defun agent-doc--edit-documents (edit)
  "EDIT as a list of (URI VERSION EDITS), or a string naming the refusal."
  (let ((document-changes (plist-get edit :documentChanges))
        (changes (plist-get edit :changes)))
    (cond
     (document-changes
      (catch 'refuse
        (cl-loop for change across document-changes
                 for document = (plist-get change :textDocument)
                 unless (and document (plist-member change :edits))
                 do (throw 'refuse "only text document edits are supported")
                 collect (list (plist-get document :uri)
                               (plist-get document :version)
                               (append (plist-get change :edits) nil)))))
     (t
      (cl-loop for (uri edits) on changes by #'cddr
               collect (list (substring (symbol-name uri) 1) nil
                             (append edits nil)))))))

(defun agent-doc--apply-workspace-edit (server edit)
  (let ((documents (agent-doc--edit-documents edit))
        (resolved nil)
        (failure nil))
    (if (stringp documents)
        (setq failure documents)
      (cl-loop for (uri version edits) in documents
               for buffer = (agent-doc--uri-buffer server uri)
               do (cond
                   ((not (buffer-live-p buffer))
                    (setq failure (format "%s is not open" uri)))
                   ((buffer-local-value 'buffer-read-only buffer)
                    (setq failure (format "%s is read-only" uri)))
                   (t
                    (with-current-buffer buffer
                      (agent-doc-flush)
                      (let ((current (agent-doc--version)))
                        (if (and version (not (equal version current)))
                            (setq failure
                                  (format "the buffer is at version %s, not %s"
                                          current version))
                          (push (cons buffer edits) resolved))))))
               until failure))
    (if failure
        (list :applied :json-false :failureReason failure)
      (dolist (entry (nreverse resolved))
        (with-current-buffer (car entry)
          (agent-doc--apply-text-edits (cdr entry))
          (agent-doc-flush)))
      (list :applied t))))

(defun agent-doc--apply-text-edits (edits)
  "Apply the LSP EDITS, all made against the current text, as one step."
  (save-restriction
    (widen)
    (let* ((index 0)
           (ranges
            (mapcar (lambda (edit)
                      (let ((range (plist-get edit :range)))
                        (prog1 (list (agent-doc--point (plist-get range :start))
                                     (agent-doc--point (plist-get range :end))
                                     (or (plist-get edit :newText) "")
                                     index)
                          (cl-incf index))))
                    edits))
           ;; From the end, so earlier positions stay valid; inserts at one
           ;; position keep their order.
           (ranges (sort ranges (lambda (a b)
                                  (or (> (car a) (car b))
                                      (and (= (car a) (car b))
                                           (> (nth 3 a) (nth 3 b)))))))
           ;; A caret right at an insert stays on its character, after the
           ;; inserted text.
           (caret (copy-marker (point) t))
           (windows (mapcar (lambda (window)
                              (cons window (copy-marker (window-point window) t)))
                            (get-buffer-window-list (current-buffer) nil t)))
           (group (prepare-change-group))
           (done nil))
      (undo-boundary)
      (unwind-protect
          (progn
            (activate-change-group group)
            (save-excursion
              (pcase-dolist (`(,beg ,end ,text ,_) ranges)
                (goto-char beg)
                (unless (= beg end) (delete-region beg end))
                (unless (string-empty-p text) (insert text))))
            (setq done t))
        (if done
            (progn (accept-change-group group)
                   (undo-amalgamate-change-group group))
          (cancel-change-group group))
        (goto-char caret)
        (set-marker caret nil)
        (pcase-dolist (`(,window . ,marker) windows)
          (when (window-live-p window)
            (set-window-point window marker))
          (set-marker marker nil)))
      (undo-boundary))))

;; `agent-doc/persistCurrent' (EDITOR-API.md section 3.4): save the buffer
;; only while it shows exactly the revision the controller asks to persist
;; (the same version, content hash and byte length).  The answer is `saved',
;; `rejected' (the buffer shows another revision; nothing is written) or
;; `deferred' (the write failed, or another program changed the file since
;; Emacs visited or saved it; the controller asks again).  Over another
;; program's write, `save-buffer' would ask whether to overwrite it, so the
;; save waits for the operator's own conflict flow, unless the file already
;; holds exactly this revision: nothing is lost then, and the client takes
;; the file's time as Emacs does when the first edit of a buffer meets an
;; identical file (`userlock--check-content-unchanged').
(defun agent-doc--file-holds-p (bytes)
  "Whether the current buffer's file holds exactly BYTES."
  (let ((file buffer-file-name))
    (and file
         (file-readable-p file)
         (with-temp-buffer
           (set-buffer-multibyte nil)
           (insert-file-contents-literally file)
           (string= (buffer-string) bytes)))))

(defun agent-doc-persist-current (params)
  "Answer the `agent-doc/persistCurrent' PARAMS of the bridge."
  (let* ((document (plist-get params :textDocument))
         (uri (plist-get document :uri))
         (version (plist-get document :version))
         (buffer (and uri (or (cl-find-if
                               (lambda (buffer)
                                 (with-current-buffer buffer
                                   (and (eglot-managed-p)
                                        (equal (agent-doc--uri) uri))))
                               (buffer-list))
                              (let ((path (agent-doc--uri-to-path uri)))
                                (and path (find-buffer-visiting path)))))))
    (if (not (buffer-live-p buffer))
        (list :outcome "rejected" :reason "the buffer is not loaded")
      (with-current-buffer buffer
        (let* ((current (agent-doc--version))
               (bytes (encode-coding-string
                       (save-restriction
                         (widen)
                         (buffer-substring-no-properties (point-min) (point-max)))
                       'utf-8 t)))
          (cond
           ((and version (not (equal version current)))
            (list :outcome "rejected"
                  :reason (format "the buffer is at version %s, not %s"
                                  current version)))
           ((or (not (equal (length bytes)
                            (plist-get params :expectedContentLength)))
                (not (equal (secure-hash 'sha256 bytes)
                            (plist-get params :expectedContentHash))))
            (list :outcome "rejected"
                  :reason "the buffer shows another revision"))
           ((and (not (verify-visited-file-modtime buffer))
                 (not (agent-doc--file-holds-p bytes)))
            ;; Saving now would ask whether to overwrite another write.
            (list :outcome "deferred" :reason "the file changed on disk"))
           (t
            (condition-case err
                (let ((before-save-hook nil)
                      (require-final-newline nil)
                      (inhibit-message t))
                  (unless (verify-visited-file-modtime buffer)
                    ;; The file holds exactly this revision.
                    (set-visited-file-modtime))
                  (save-buffer)
                  (list :outcome "saved"))
              (error (list :outcome "deferred"
                           :reason (error-message-string err)))))))))))

(cl-defmethod eglot-handle-request
  ((_server agent-doc-eglot-server) (_method (eql agent-doc/persistCurrent))
   &rest params &key &allow-other-keys)
  "Save a buffer when the bridge asks (`agent-doc/persistCurrent')."
  (agent-doc-persist-current params))

;; `agent-doc/documentState' (EDITOR-API.md section 3.6): the buffer's
;; attach and replica health, kept in `agent-doc-state' and announced to
;; `agent-doc-state-functions'.
(defvar-local agent-doc-state nil
  "The last `agent-doc/documentState' of this buffer, a plist.")

(cl-defmethod eglot-handle-notification
  ((server agent-doc-eglot-server) (_method (eql agent-doc/documentState))
   &rest params &key &allow-other-keys)
  "Record the bridge's state of a session buffer."
  (let* ((uri (plist-get (plist-get params :textDocument) :uri))
         (buffer (and uri (agent-doc--uri-buffer server uri))))
    (when (buffer-live-p buffer)
      (with-current-buffer buffer
        (setq agent-doc-state params)
        (force-mode-line-update)
        (run-hook-with-args 'agent-doc-state-functions params)))))

(defun agent-doc-mode-line (&optional buffer)
  "A short mode-line item for BUFFER: empty unless the bridge reported."
  (let* ((state (buffer-local-value 'agent-doc-state (or buffer (current-buffer))))
         (attachment (plist-get state :attachment))
         (delivery (plist-get state :delivery)))
    (cond ((null state) "")
          ((not (equal attachment "attached")) (format "agent-doc: %s" attachment))
          ((equal delivery "pending") "agent-doc: delivering")
          ((equal delivery "stalled") "agent-doc: delivery stalled")
          (t "agent-doc"))))

;; `agent-doc/caret' (EDITOR-API.md section 3.3): the caret and the active
;; region, sent `agent-doc-caret-debounce-seconds' after the last command.
;; The buffer's pending changes go first, so the position names text the
;; bridge has.
(defvar-local agent-doc--caret-timer nil)
(defvar-local agent-doc--caret-sent nil)

(defun agent-doc--caret-window (buffer)
  (if (eq (window-buffer (selected-window)) buffer)
      (selected-window)
    (get-buffer-window buffer t)))

(defun agent-doc--send-caret (buffer)
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (setq agent-doc--caret-timer nil)
      (let ((server (agent-doc-client))
            (window (agent-doc--caret-window buffer)))
        (when (and window (agent-doc--serves server :caret))
          (agent-doc-flush)
          (let ((params (list :textDocument (list :uri (agent-doc--uri))
                              :position (agent-doc--lsp-position
                                         (window-point window)))))
            (when (and (eq window (selected-window)) (region-active-p))
              (setq params (append params
                                   (list :selection
                                         (list :start (agent-doc--lsp-position (mark))
                                               :end (plist-get params :position))))))
            (unless (equal params agent-doc--caret-sent)
              (setq agent-doc--caret-sent params)
              (jsonrpc-notify server :agent-doc/caret params))))))))

(defun agent-doc--caret-moved ()
  (when agent-doc--caret-timer
    (cancel-timer agent-doc--caret-timer))
  (setq agent-doc--caret-timer
        (run-with-timer agent-doc-caret-debounce-seconds nil
                        #'agent-doc--send-caret (current-buffer))))

(define-minor-mode agent-doc-mode
  "Buffer-local agent-doc features of a buffer the bridge manages.
It is on while the agent-doc bridge manages the buffer."
  :lighter (:eval (let ((item (agent-doc-mode-line)))
                    (if (string-empty-p item) "" (concat " " item))))
  (if agent-doc-mode
      (progn
        (setq agent-doc--caret-sent nil)
        (add-hook 'post-command-hook #'agent-doc--caret-moved nil t))
    (remove-hook 'post-command-hook #'agent-doc--caret-moved t)
    (when agent-doc--caret-timer
      (cancel-timer agent-doc--caret-timer)
      (setq agent-doc--caret-timer nil))))

(defun agent-doc--sync-mode ()
  (if (and (eglot-managed-p) (agent-doc--server))
      (unless agent-doc-mode (agent-doc-mode 1))
    (when agent-doc-mode (agent-doc-mode -1))))

;;;; Commands (EDITOR-API.md section 3.5).  Clients never type into tmux.

(defun agent-doc--context ()
  (let ((path (agent-doc--buffer-path)))
    (if (not (and path (agent-doc--markdown-p)))
        (progn (agent-doc--notify "the current buffer is not a Markdown file")
               nil)
      (let ((root (car (agent-doc-project-root path))))
        (list :buffer (current-buffer) :path path :root root
              :rel (agent-doc--relative root path))))))

(defun agent-doc--save (buffer)
  (with-current-buffer buffer
    (when (buffer-modified-p)
      (save-buffer))))

(defun agent-doc--cli (args root progress callback)
  "Run agent-doc with ARGS from ROOT, then call CALLBACK with the result.
With PROGRESS, the command reports its bootstrap phases on stderr and is
stopped only after `agent-doc-progress-idle-seconds' without one, or
after `agent-doc-progress-cap-seconds' (`editors/SPEC.md' section 1b)."
  (let* ((argv (cons (agent-doc-binary) args))
         (default-directory (file-name-as-directory root))
         (process-environment (if progress
                                  (cons "AGENT_DOC_PROGRESS=1" process-environment)
                                process-environment))
         (stdout (generate-new-buffer " *agent-doc-cli*"))
         (started (float-time))
         (last-activity started)
         (last-phase nil)
         (errors nil)
         (partial "")
         (timed-out nil)
         (exited nil)
         (stderr-closed nil)
         (finished nil)
         timer process stderr)
    (cl-labels
        ((lines (chunk)
           (let ((pieces (split-string (concat partial chunk) "[\r\n]")))
             (setq partial (car (last pieces)))
             (dolist (line (butlast pieces))
               (unless (string-empty-p line)
                 (if (string-match "\\`\\[progress\\] phase=\\([^ \t]+\\)" line)
                     (setq last-phase (match-string 1 line)
                           last-activity (float-time))
                   (push line errors))))))
         (finish ()
           (when (and exited stderr-closed (not finished))
             (setq finished t)
             (when timer (cancel-timer timer))
             (lines "\n")
             (let ((output (with-current-buffer stdout (buffer-string))))
               (kill-buffer stdout)
               (funcall callback
                        (list :argv argv
                              :code (process-exit-status process)
                              :stdout output
                              :stderr (string-join (nreverse errors) "\n")
                              :timed-out timed-out
                              :last-phase last-phase))))))
      (setq stderr
            (make-pipe-process
             :name "agent-doc-cli-stderr" :noquery t
             :coding 'utf-8
             :filter (lambda (_process chunk) (lines chunk))
             :sentinel (lambda (proc _event)
                         (unless (process-live-p proc)
                           (setq stderr-closed t)
                           (finish)))))
      (condition-case err
          (setq process
                (make-process
                 :name "agent-doc-cli" :command argv :buffer stdout
                 :stderr stderr :noquery t :connection-type 'pipe
                 :coding 'utf-8
                 :sentinel (lambda (proc _event)
                             (unless (process-live-p proc)
                               (setq exited t)
                               (finish)))))
        (error
         (delete-process stderr)
         (kill-buffer stdout)
         (funcall callback (list :argv argv :code -1 :stdout ""
                                 :stderr (error-message-string err)))))
      (when (and process progress)
        (setq timer
              (run-with-timer
               1 1 (lambda ()
                     (let ((now (float-time)))
                       (when (and (process-live-p process)
                                  (or (> (- now last-activity)
                                         agent-doc-progress-idle-seconds)
                                      (> (- now started)
                                         agent-doc-progress-cap-seconds)))
                         (setq timed-out t)
                         (signal-process process 'TERM)))))))
      process)))

(defun agent-doc--describe-failure (result)
  (if (plist-get result :timed-out)
      (format "timed out after phase %s" (or (plist-get result :last-phase) "none"))
    (let ((detail (string-trim (if (string-empty-p (or (plist-get result :stderr) ""))
                                   (or (plist-get result :stdout) "")
                                 (plist-get result :stderr)))))
      (if (string-empty-p detail)
          (format "exit status %s" (plist-get result :code))
        detail))))

(defun agent-doc--finish (action result)
  "Report ACTION's RESULT and run `agent-doc-command-functions'."
  (if (and (eql (plist-get result :code) 0) (not (plist-get result :timed-out)))
      (let ((output (string-trim (or (plist-get result :stdout) ""))))
        (agent-doc--notify "%s" (if (string-empty-p output) (concat action " done") output)))
    (agent-doc--notify "%s failed: %s" action (agent-doc--describe-failure result)))
  (run-hook-with-args 'agent-doc-command-functions
                      (append (list :action action) result)))

(defun agent-doc-run ()
  "Submit the current session document.
Save it, start its pane, then route the plain `agent-doc <FILE>' reopen to
it (`editors/SPEC.md' section 1)."
  (interactive)
  (when-let* ((ctx (agent-doc--context)))
    (let ((rel (plist-get ctx :rel))
          (root (plist-get ctx :root)))
      (agent-doc--save (plist-get ctx :buffer))
      (agent-doc--notify "running %s" rel)
      (agent-doc--cli
       (list "tmux" "start" rel) root t
       (lambda (started)
         (if (or (not (eql (plist-get started :code) 0))
                 (plist-get started :timed-out))
             (agent-doc--finish "run" started)
           (agent-doc--cli
            (list "route" rel "--dispatch-only" "--plain-trigger"
                  "--wait-for-ready" (number-to-string agent-doc-route-wait-for-ready))
            root nil
            (lambda (routed) (agent-doc--finish "run" routed)))))))))

(defun agent-doc-start ()
  "Save the document, then start agent-doc in its tmux pane.
See `editors/SPEC.md' section 1b."
  (interactive)
  (when-let* ((ctx (agent-doc--context)))
    (agent-doc--save (plist-get ctx :buffer))
    (agent-doc--cli
     (list "tmux" "start" (plist-get ctx :rel) "--client-id" (agent-doc-client-id))
     (plist-get ctx :root) t
     (lambda (result) (agent-doc--finish "start" result)))))

(defun agent-doc-split-position (&optional window)
  "The side WINDOW takes in its frame's top-level split, or nil.
nil when the window is alone or in the middle."
  (let* ((window (or window (selected-window)))
         (root (car (window-tree (window-frame window)))))
    (unless (windowp root)
      (let ((children (cddr root))
            (sides (if (car root) '("top" "bottom") '("left" "right")))
            (holds (lambda (node)
                     (if (windowp node)
                         (eq node window)
                       (memq window (flatten-tree (cddr node)))))))
        (cond ((funcall holds (car children)) (car sides))
              ((funcall holds (car (last children))) (cadr sides)))))))

(defun agent-doc-claim (&optional position)
  "Claim the document for the tmux pane at POSITION.
Without POSITION, it is the selected window's side of the split
\(`editors/SPEC.md' section 2)."
  (interactive
   (list (when current-prefix-arg
           (completing-read "Position: " '("left" "right" "top" "bottom") nil t))))
  (when-let* ((ctx (agent-doc--context)))
    (let* ((position (if (and position (not (string-empty-p position)))
                         position
                       (agent-doc-split-position)))
           (args (append (list "claim" (plist-get ctx :rel))
                         (when position (list "--position" position)))))
      (agent-doc--cli args (plist-get ctx :root) nil
                      (lambda (result) (agent-doc--finish "claim" result))))))

;;;; The queue view (EDITOR-API.md section 3.6): `agent-doc/queueView' of
;;;; the live buffer, in a special-mode buffer.  RET on a row jumps to it.

(defvar-local agent-doc--queue-source nil)
(defvar-local agent-doc--queue-view nil)

(defvar agent-doc-queue-mode-map
  (let ((map (make-sparse-keymap)))
    (define-key map (kbd "RET") #'agent-doc-queue-goto)
    (define-key map (kbd "g") #'agent-doc-queue-refresh)
    map))

(define-derived-mode agent-doc-queue-mode special-mode "agent-doc-queue"
  "The queue view of an agent-doc session buffer.")

(defun agent-doc-queue-goto ()
  "Jump to the queue row at point in its session buffer."
  (interactive)
  (let* ((rows (plist-get agent-doc--queue-view :lines))
         (index (1- (line-number-at-pos)))
         (row (and (< index (length rows)) (aref rows index)))
         (line (and row (plist-get row :line)))
         (source agent-doc--queue-source))
    (when (and line (buffer-live-p source))
      (pop-to-buffer source)
      (goto-char (point-min))
      (forward-line (1- line)))))

(defun agent-doc-queue-refresh ()
  "Ask the bridge for the queue view again."
  (interactive)
  (when (buffer-live-p agent-doc--queue-source)
    (agent-doc-queue agent-doc--queue-source)))

(defun agent-doc--show-queue (source view)
  (let ((buffer (get-buffer-create
                 (format "*agent-doc-queue: %s*" (buffer-name source))))
        (text (or (plist-get view :text) "")))
    (with-current-buffer buffer
      (agent-doc-queue-mode)
      (let ((inhibit-read-only t))
        (erase-buffer)
        (insert (string-remove-suffix "\n" text))
        (goto-char (point-min)))
      (setq agent-doc--queue-source source
            agent-doc--queue-view view))
    (unless (get-buffer-window buffer)
      (pop-to-buffer buffer '(display-buffer-at-bottom)))
    buffer))

(defun agent-doc-queue (&optional buffer)
  "Show the queue view of the session BUFFER (`agent-doc/queueView').
The bridge reads the live buffer, so unsaved rows are in it."
  (interactive)
  (let* ((source (or buffer (current-buffer)))
         (server (agent-doc-client source))
         (announce (lambda (data)
                     (run-hook-with-args 'agent-doc-queue-functions
                                         (append (list :source source) data)))))
    (if (not (agent-doc--serves server :queueView))
        (progn
          (agent-doc--notify "the bridge serves no queue view for this buffer")
          (funcall announce (list :error "unsupported")))
      (agent-doc-flush source)
      (let* ((window (get-buffer-window source))
             (width (if window (window-body-width window) (frame-width))))
        (jsonrpc-async-request
         server :agent-doc/queueView
         (list :textDocument (list :uri (with-current-buffer source (agent-doc--uri)))
               :options (list :width (max width 24)))
         :success-fn
         (lambda (view)
           (if (not (consp view))
               (progn
                 (agent-doc--notify "queue view: not a session document")
                 (funcall announce (list :error "not a session document")))
             (funcall announce (list :buffer (agent-doc--show-queue source view)
                                     :view view))))
         :error-fn
         (lambda (error)
           (let ((reason (or (plist-get error :message) (format "%S" error))))
             (agent-doc--notify "queue view: %s" reason)
             (funcall announce (list :error reason))))
         :timeout-fn
         (lambda ()
           (agent-doc--notify "queue view: timed out")
           (funcall announce (list :error "timed out"))))))))

;;;; Setup.

(defvar agent-doc-command-map
  (let ((map (make-sparse-keymap)))
    (define-key map "r" #'agent-doc-run)
    (define-key map "s" #'agent-doc-start)
    (define-key map "c" #'agent-doc-claim)
    (define-key map "q" #'agent-doc-queue)
    map)
  "Keymap of the agent-doc commands; bind it to a prefix key.")
(fset 'agent-doc-command-map agent-doc-command-map)

(defun agent-doc--after-save ()
  ;; A buffer outside a project attaches once a save gives it a session
  ;; marker.
  (agent-doc--maybe-attach))

;;;###autoload
(define-minor-mode agent-doc-global-mode
  "Attach the agent-doc bridge to the Markdown buffers of agent-doc projects."
  :global t
  :group 'agent-doc
  (if agent-doc-global-mode
      (progn
        (add-hook 'project-find-functions #'agent-doc--project-find)
        (add-hook 'after-change-major-mode-hook #'agent-doc--maybe-attach)
        (add-hook 'after-save-hook #'agent-doc--after-save)
        (add-hook 'eglot-managed-mode-hook #'agent-doc--sync-mode)
        ;; Buffers already open.
        (dolist (buffer (buffer-list))
          (with-current-buffer buffer
            (agent-doc--maybe-attach))))
    (remove-hook 'project-find-functions #'agent-doc--project-find)
    (remove-hook 'after-change-major-mode-hook #'agent-doc--maybe-attach)
    (remove-hook 'after-save-hook #'agent-doc--after-save)))

(provide 'agent-doc)
;;; agent-doc.el ends here
