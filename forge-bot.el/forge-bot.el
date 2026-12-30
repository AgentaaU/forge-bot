;;; forge-bot.el --- Inspect and manage a forge-bot server -*- lexical-binding: t; -*-

;; Version: 0.1.0
;; Package-Requires: ((emacs "28.1"))
;; Keywords: tools

;;; Commentary:

;; Set `forge-bot-url' and run M-x forge-bot.  See README.md for keys
;; and information about configuring an operator token.

;;; Code:

(require 'auth-source)
(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'hl-line)
(require 'json)
(require 'seq)
(require 'subr-x)
(require 'tabulated-list)
(require 'url)
(require 'url-http)
(require 'url-util)
(defvar url-asynchronous)
(defvar url-http-response-status)
(defvar url-http-end-of-headers)

(defgroup forge-bot nil
  "A client for the forge-bot dashboard."
  :group 'tools)

(defcustom forge-bot-url "http://127.0.0.1:8080"
  "Base URL of the forge-bot service."
  :type 'string)

(defcustom forge-bot-recipient ""
  "Default human login for the notifications inbox."
  :type 'string)

(defcustom forge-bot-auto-refresh t
  "Whether to refresh visible status, details, statistics and inbox buffers."
  :type 'boolean)

(defcustom forge-bot-request-timeout 15
  "Number of seconds to wait for an HTTP response."
  :type 'number)

(defface forge-bot-title
  '((t :inherit bold :height 1.2))
  "Title of a forge-bot page.")

(defface forge-bot-heading
  '((t :inherit font-lock-keyword-face :weight bold))
  "Section heading on a forge-bot page.")

(defface forge-bot-identifier
  '((t :inherit font-lock-function-name-face))
  "Thread, user, agent or model name.")

(defface forge-bot-running
  '((t :inherit success :weight bold))
  "A thread with an active run.")

(defface forge-bot-queued
  '((t :inherit warning :weight bold))
  "A thread waiting for a worker.")

(defface forge-bot-zombie
  '((t :inherit error :weight bold))
  "An open issue with an outstanding mention and no active work.")

(defface forge-bot-action
  '((t :inherit link :weight bold))
  "An action in a forge-bot buffer.")

(defvar-local forge-bot--view-line nil
  "View summary and key hints shown when the tab line is available.")

(defvar-local forge-bot--server nil)
(defvar-local forge-bot--view nil)
(defvar-local forge-bot--argument nil)
(defvar-local forge-bot--snapshot nil)
(defvar-local forge-bot--timer nil)
(defvar-local forge-bot--request-buffer nil)
(defvar-local forge-bot--request-timer nil)
(defvar-local forge-bot--auth-policy nil
  "HTTP challenge handling for this retrieval buffer.
Use `anonymous' for post summaries, `operator' for admin requests,
and nil for ordinary URL handling.")

(define-error 'forge-bot--missing-endpoint "forge-bot HTTP 404")

(defvar-local forge-bot--header-source nil
  "Original header built by `tabulated-list-init-header'.")

(defun forge-bot--scroll-header (header hscroll &optional indent)
  "Clip HEADER by HSCROLL columns, keeping INDENT fixed.
INDENT is the line-number width included in Emacs 28's absolute
alignments.  Newer Emacs keeps it in `header-line-indent-width'."
  (let ((pos 0)
        (column 0)
        parts)
    (while (< pos (length header))
      (let* ((end (next-single-property-change pos 'display header (length header)))
             (display (get-text-property pos 'display header))
             (align (and (eq (car-safe display) 'space)
                         (plist-get (cdr display) :align-to))))
        (if align
            (setq column (if indent (round (- align indent)) (nth 2 align)))
          (let* ((title (substring header pos end))
                 (width (string-width title))
                 (clip (max 0 (- hscroll column))))
            (when (< clip width)
              (let ((start (max 0 (- column hscroll))))
                (push (propertize
                       " " 'face 'fixed-pitch 'display
                       `(space :align-to ,(if indent (+ indent start)
                                            `(+ header-line-indent-width ,start))))
                      parts)
                (push (if (zerop clip) title
                        (truncate-string-to-width title width clip ?\s))
                      parts)))
            (setq column (+ column width))))
        (setq pos end)))
    (apply #'concat (nreverse parts))))

(defun forge-bot--header-line ()
  "Return the table header for the window currently being redisplayed."
  ;; Emacs temporarily selects the window whose header line it evaluates.
  (let ((hscroll (window-hscroll)))
    (cond
     ((zerop hscroll) forge-bot--header-source)
     ((stringp forge-bot--header-source)
      (let* ((display (get-text-property 0 'display forge-bot--header-source))
             (indent (- (plist-get (cdr display) :align-to)
                        (max 0 tabulated-list-padding))))
        (forge-bot--scroll-header forge-bot--header-source hscroll indent)))
     (t
      (pcase-let ((`(,prefix ,indent ,header) forge-bot--header-source))
        (list prefix indent (forge-bot--scroll-header header hscroll)))))))

(defun forge-bot--install-header ()
  "Use a per-window header after Tabulated List builds a Forge-Bot header."
  (when (and (derived-mode-p 'forge-bot-table-mode)
             tabulated-list-use-header-line)
    (setq forge-bot--header-source header-line-format
          header-line-format '(:eval (forge-bot--header-line)))))

;; Sorting and resizing also rebuild the header through this function.
(advice-add 'tabulated-list-init-header :after #'forge-bot--install-header)

(define-derived-mode forge-bot-table-mode tabulated-list-mode "Forge-Bot"
  "Display forge-bot rows."
  (setq-local truncate-lines t)
  (hl-line-mode 1)
  (add-hook 'kill-buffer-hook #'forge-bot--cleanup nil t)
  (add-hook 'change-major-mode-hook #'forge-bot--cleanup nil t)
  (add-hook 'tabulated-list-revert-hook #'forge-bot-refresh nil t))

(define-derived-mode forge-bot-page-mode special-mode "Forge-Bot"
  "Display forge-bot details, roles and operator controls."
  (setq-local word-wrap t)
  (setq-local truncate-lines nil)
  (add-hook 'kill-buffer-hook #'forge-bot--cleanup nil t)
  (add-hook 'change-major-mode-hook #'forge-bot--cleanup nil t))

(dolist (map (list forge-bot-table-mode-map forge-bot-page-mode-map))
  (define-key map (kbd "g") #'forge-bot-refresh)
  (define-key map (kbd "s") #'forge-bot)
  (define-key map (kbd "S") #'forge-bot-statistics)
  (define-key map (kbd "r") #'forge-bot-role)
  (define-key map (kbd "n") #'forge-bot-notifications)
  (define-key map (kbd "a") #'forge-bot-admin)
  (define-key map (kbd "f") #'forge-bot-filter)
  (define-key map (kbd "b") #'forge-bot-browse))
(define-key forge-bot-table-mode-map (kbd "RET") #'forge-bot-open)
(define-key forge-bot-page-mode-map (kbd "TAB") #'forward-button)
(define-key forge-bot-page-mode-map (kbd "<backtab>") #'backward-button)

(defun forge-bot--base-url (url)
  (let* ((base (string-remove-suffix "/" (string-trim url)))
         (parsed (url-generic-parse-url base)))
    (unless (and (member (url-type parsed) '("http" "https"))
                 (not (string-empty-p (or (url-host parsed) "")))
                 (not (url-user parsed))
                 (not (url-password parsed))
                 (not (string-match-p "[?#[:space:][:cntrl:]]" base)))
      (user-error "Set forge-bot-url to a forge-bot HTTP or HTTPS base URL"))
    base))

(defun forge-bot--token ()
  (let* ((url (url-generic-parse-url forge-bot--server))
         (entry (car (auth-source-search :host (url-host url)
                                         :port (number-to-string (url-port url))
                                         :user "operator" :require '(:secret)
                                         :max 1)))
         (secret (plist-get entry :secret))
         (token (if (functionp secret) (funcall secret) secret)))
    (when (and token (string-match-p "[[:space:][:cntrl:]]" token))
      (user-error "Invalid forge-bot operator token in auth-source"))
    (unless (equal token "") token)))

(defun forge-bot--response ()
  (unless (and (bound-and-true-p url-http-response-status)
               (bound-and-true-p url-http-end-of-headers))
    (error "No HTTP response from forge-bot"))
  (let* ((code url-http-response-status)
         (body (decode-coding-string
                (buffer-substring-no-properties
                 (min (1+ url-http-end-of-headers) (point-max)) (point-max))
                'utf-8)))
    (cond
     ((= code 204) nil)
     ((<= 200 code 299)
      (json-parse-string body :object-type 'alist :array-type 'list
                         :null-object nil :false-object :false))
     ((= code 401)
      (error "HTTP 401 from forge-bot. Check the operator token in auth-source"))
     ((and (= code 404) (string-empty-p (string-trim body)))
      (signal 'forge-bot--missing-endpoint nil))
     (t
      (error "forge-bot HTTP %d%s" code
             (if (or (string-empty-p (string-trim body))
                     (string-match-p "\\`[[:space:]]*<" body))
                 ""
               (concat " " (truncate-string-to-width
                            (string-trim body) 300 nil nil t))))))))

(defun forge-bot--request (path &optional payload callback)
  "Send a request to PATH, using POST when PAYLOAD is supplied.
With CALLBACK, return the retrieval buffer and handle the response there."
  (let* ((url (concat forge-bot--server path))
         (policy (cond ((string-prefix-p "/admin" path) 'operator)
                       ((equal path "/") 'anonymous)))
         (url-request-method (if payload "POST" "GET"))
         (url-request-data (when payload
                             (encode-coding-string (json-serialize payload)
                                                   'utf-8)))
         (url-request-extra-headers
          (append '(("Accept" . "application/json")
                    ("Cache-Control" . "no-cache"))
                  (when payload '(("Content-Type" . "application/json")))
                  (when-let* ((token (and (eq policy 'operator) (forge-bot--token))))
                    (list (cons "Authorization" (concat "Bearer " token))))))
         (url-max-redirections 0)
         (url-automatic-caching nil))
    (if callback
        (forge-bot--start-request url callback policy)
      (forge-bot--await-response url policy))))

(defun forge-bot--start-request (url callback policy)
  (let* ((url-asynchronous t)
         (buffer (url-retrieve url callback nil t t)))
    (when (buffer-live-p buffer)
      (with-current-buffer buffer
        (setq-local url-max-redirections 0
                    forge-bot--auth-policy policy))
      buffer)))

(defun forge-bot--handle-authentication (handle proxy)
  ;; Return t to deliver the original 401 to the callback without a retry.
  (if (or (eq forge-bot--auth-policy 'anonymous)
          (and (eq forge-bot--auth-policy 'operator) (not proxy)))
      t
    (funcall handle proxy)))

(advice-add 'url-http-handle-authentication :around #'forge-bot--handle-authentication)

(defun forge-bot--dispose-request (buffer)
  (when (buffer-live-p buffer)
    ;; Completed connections may already be back in URL's keep-alive pool.
    ;; A process still attached to this retrieval belongs to this request.
    (when-let* ((process (get-buffer-process buffer)))
      (set-process-query-on-exit-flag process nil)
      ;; The URL sentinel can retry a request when its connection closes.
      (set-process-sentinel process #'ignore)
      (delete-process process))
    (when (buffer-live-p buffer)
      (kill-buffer buffer))))

(defun forge-bot--await-response (url policy)
  (let* ((response nil)
         (deadline (+ (float-time) forge-bot-request-timeout))
         (request (forge-bot--start-request url (lambda (_) (setq response (current-buffer)))
                                            policy)))
    (unless request
      (error "Could not reach forge-bot"))
    (unwind-protect
        (progn
          (while (and (not response) (buffer-live-p request) (< (float-time) deadline))
            (accept-process-output nil 0.05))
          (unless response
            (error "Timed out waiting for forge-bot"))
          (with-current-buffer response
            (forge-bot--response)))
      (forge-bot--dispose-request request))))

(defun forge-bot--query (path name value)
  (if (or (null value) (string-empty-p value))
      path
    (concat path "?" name "=" (url-hexify-string value))))

(defun forge-bot--path ()
  (pcase forge-bot--view
    ('status (forge-bot--query "/status.json" "q" forge-bot--argument))
    ('details (forge-bot--query "/status/details.json" "key" forge-bot--argument))
    ('statistics "/statistics.json")
    ('role "/role.json")
    ('notifications (forge-bot--query "/notifications.json" "recipient"
                                      forge-bot--argument))
    ('admin (forge-bot--query "/admin/snapshot" "repository" forge-bot--argument))))

(defun forge-bot--cancel-request ()
  (when (timerp forge-bot--request-timer)
    (cancel-timer forge-bot--request-timer)
    (setq forge-bot--request-timer nil))
  (let ((request forge-bot--request-buffer))
    (setq forge-bot--request-buffer nil)
    (forge-bot--dispose-request request)))

(defun forge-bot--cleanup ()
  (forge-bot--cancel-request)
  (when (timerp forge-bot--timer)
    (cancel-timer forge-bot--timer)
    (setq forge-bot--timer nil)))

(defun forge-bot--refresh-error (error)
  (setq header-line-format
        (list (propertize (format " %s" (error-message-string error)) 'face 'error))))

(defun forge-bot--missing-view (error)
  (let ((path (pcase forge-bot--view
                ('admin (forge-bot--query "/admin" "repository" forge-bot--argument))
                ('details (forge-bot--query "/status/details" "key" forge-bot--argument))
                ('role "/role")
                ('statistics "/statistics"))))
    (if path
        (let ((inhibit-read-only t))
          (setq forge-bot--snapshot nil
                forge-bot--view-line nil
                header-line-format nil)
          (erase-buffer)
          (insert "Upgrade the forge-bot server to use this view in Emacs.\n\n")
          (let ((start (point)))
            (forge-bot--button "Open in browser" #'browse-url (concat forge-bot--server path))
            (insert "\n")
            (goto-char start)))
      (forge-bot--refresh-error error))))

(defun forge-bot--refreshed (target success failure status)
  (let ((response (current-buffer)))
    (unwind-protect
        (when (buffer-live-p target)
          (with-current-buffer target
            (when (eq response forge-bot--request-buffer)
              (setq forge-bot--request-buffer nil)
              (forge-bot--cancel-request)
              (condition-case error
                  (let ((data (with-current-buffer response
                                (when (and (not (bound-and-true-p url-http-response-status))
                                           (plist-get status :error))
                                  (error "Could not reach forge-bot"))
                                (forge-bot--response))))
                    (setq forge-bot--snapshot data)
                    (funcall success))
                (error (funcall failure error))))))
      (forge-bot--dispose-request response))))

(defun forge-bot--timeout (target request failure)
  (when (buffer-live-p target)
    (with-current-buffer target
      (when (eq forge-bot--request-buffer request)
        (forge-bot--cancel-request)
        (funcall failure '(error "Timed out waiting for forge-bot"))))))

(defun forge-bot--fetch-snapshot (path success failure)
  "Load PATH into the current buffer's snapshot, then call SUCCESS.
Call FAILURE with the error if the request fails or times out."
  (unless (buffer-live-p forge-bot--request-buffer)
    (let* ((target (current-buffer))
           (callback (apply-partially #'forge-bot--refreshed target success failure)))
      (condition-case error
          (progn
            (setq forge-bot--request-buffer (forge-bot--request path nil callback))
            (unless forge-bot--request-buffer
              (error "Could not reach forge-bot"))
            (setq forge-bot--request-timer
                  (run-at-time forge-bot-request-timeout nil #'forge-bot--timeout
                               target forge-bot--request-buffer failure)))
        (error (funcall failure error))))))

(defun forge-bot-refresh ()
  "Refresh the current forge-bot buffer."
  (interactive)
  (unless forge-bot--view
    (user-error "This is not a forge-bot buffer"))
  (unless forge-bot--snapshot
    (setq header-line-format " Loading forge-bot…"))
  (forge-bot--fetch-snapshot
   (forge-bot--path) #'forge-bot--render
   (lambda (error)
     (if (eq (car error) 'forge-bot--missing-endpoint)
         (forge-bot--missing-view error)
       (forge-bot--refresh-error error)))))

(defun forge-bot--refresh-visible (buffer)
  (when (and forge-bot-auto-refresh (get-buffer-window buffer t))
    (with-current-buffer buffer
      (when (or (not (eq forge-bot--view 'details))
                (not (equal (alist-get 'state (alist-get 'thread forge-bot--snapshot))
                            "idle")))
        (forge-bot-refresh)))))

(defun forge-bot--set-argument (argument)
  (unless (equal argument forge-bot--argument)
    (forge-bot--cancel-request)
    (setq forge-bot--argument argument
          forge-bot--view-line nil
          forge-bot--snapshot nil)
    (let ((inhibit-read-only t))
      (erase-buffer)))
  (forge-bot-refresh))

(defun forge-bot--open-view (view &optional argument)
  (let* ((server (or forge-bot--server (forge-bot--base-url forge-bot-url)))
         (buffer (get-buffer-create
                  (format "*forge-bot %s %s%s*" server view
                          (if (eq view 'details) (concat " " argument) ""))))
         (interval (alist-get view '((status . 15) (details . 2)
                                     (statistics . 60) (notifications . 10)))))
    (pop-to-buffer buffer)
    (unless (eq forge-bot--view view)
      (if (memq view '(details role admin))
          (forge-bot-page-mode)
        (forge-bot-table-mode))
      (setq forge-bot--server server forge-bot--view view)
      (when interval
        (setq forge-bot--timer
              (run-at-time interval interval #'forge-bot--refresh-visible buffer))))
    (forge-bot--set-argument argument)))

;;;###autoload
(defun forge-bot ()
  "Open the forge-bot thread status table."
  (interactive)
  (forge-bot--open-view 'status))

;;;###autoload
(defun forge-bot-statistics ()
  "Open forge-bot token and cache statistics."
  (interactive)
  (forge-bot--open-view 'statistics "models"))

;;;###autoload
(defun forge-bot-role ()
  "Show the initial and follow-up prompt templates for each agent role."
  (interactive)
  (forge-bot--open-view 'role))

;;;###autoload
(defun forge-bot-notifications (recipient)
  "Open the forge-bot inbox for RECIPIENT."
  (interactive
   (list (if (and (not current-prefix-arg)
                  (not (string-empty-p forge-bot-recipient)))
             forge-bot-recipient
           (read-string "Human login: "))))
  (let ((recipient (string-trim recipient)))
    (when (string-empty-p recipient)
      (user-error "Enter a human login"))
    (forge-bot--open-view 'notifications recipient)))

;;;###autoload
(defun forge-bot-admin ()
  "Open the forge-bot operator controls."
  (interactive)
  (forge-bot--open-view 'admin ""))

(defun forge-bot-filter ()
  "Change the current search, grouping, recipient or repository scope."
  (interactive)
  (pcase forge-bot--view
    ('status (forge-bot--set-argument
              (string-trim (read-string "Thread or comment URL (empty for all): "
                                        forge-bot--argument))))
    ('statistics
     (setq forge-bot--argument
           (completing-read "Group by: " '("models" "repositories" "threads")
                            nil t nil nil forge-bot--argument))
     (if forge-bot--snapshot (forge-bot--render) (forge-bot-refresh)))
    ('notifications (forge-bot-notifications (read-string "Human login: "
                                                          forge-bot--argument)))
    ('admin (forge-bot--set-argument
             (string-trim (read-string "Repository (empty for bot-wide): "
                                       forge-bot--argument))))
    (_ (user-error "No filter for this view"))))

(defun forge-bot--browse-location (location)
  (unless (and (stringp location) (string-match-p "\\`https?://" location))
    (user-error "No forge link here"))
  (browse-url location))

(defun forge-bot-browse ()
  "Open the forge link for the selected thread or notification."
  (interactive)
  (forge-bot--browse-location
   (if (eq forge-bot--view 'details)
       (alist-get 'location (alist-get 'thread forge-bot--snapshot))
     (cadr (tabulated-list-get-id)))))

(defun forge-bot-open ()
  "Open history for the selected thread or visit the selected notification."
  (interactive)
  (let ((id (tabulated-list-get-id)))
    (unless id (user-error "Select a row"))
    (pcase forge-bot--view
      ('status (forge-bot--open-view 'details (car id)))
      ('statistics
       (unless (equal forge-bot--argument "threads")
         (user-error "Use f to group by threads"))
       (forge-bot--open-view 'details (car id)))
      ('notifications (forge-bot-browse)))))

(defun forge-bot--cell (value &optional face)
  "Format VALUE on one line, applying FACE to nonempty values."
  (if (null value) (propertize "—" 'face 'shadow)
    (let ((text (string-trim (replace-regexp-in-string
                              "[[:space:][:cntrl:]]+" " " (format "%s" value)))))
      (if face (propertize text 'face face) text))))

(defun forge-bot--state (state)
  (forge-bot--cell state (pcase state
                           ("running" 'forge-bot-running)
                           ("queued" 'forge-bot-queued)
                           ("zombie" 'forge-bot-zombie)
                           ("idle" 'shadow))))

(defun forge-bot--cache-rate (usage)
  (let ((prompt (or (alist-get 'prompt_tokens usage) 0)))
    (when (> prompt 0)
      (format "%.1f%%" (* 100.0 (/ (float (alist-get 'cached_tokens usage)) prompt))))))

(defun forge-bot--result (success)
  (pcase success
    ('t (propertize "Succeeded" 'face 'success))
    (:false (propertize "Failed" 'face 'error))))

(defun forge-bot--thread-name (thread)
  (concat (alist-get 'repository thread)
          (when-let* ((number (alist-get 'number thread))) (format " #%s" number))
          (if (equal (alist-get 'thread_type thread) "pull_request") " (PR)" "")))

(defun forge-bot--status-table (data)
  (list
   [("State" 9 t) ("Thread" 36 t) ("Worker" 16 t) ("Agent" 12 t)
    ("Model" 20 t) ("Effort" 9 t) ("Cache hit" 9 nil :right-align t)
    ("Context" 8 nil :right-align t) ("Queued" 7 nil :right-align t) ("Runs" 5 nil :right-align t)
    ("Updated" 24 t) ("Last result" 12 t)]
   (mapcar
    (lambda (thread)
      (list (list (alist-get 'key thread) (alist-get 'location thread))
            (vector
             (forge-bot--state (alist-get 'state thread))
             (forge-bot--cell (forge-bot--thread-name thread) 'forge-bot-identifier)
             (forge-bot--cell (alist-get 'worker thread))
             (forge-bot--cell (alist-get 'agent thread) 'bold)
             (forge-bot--cell (alist-get 'model thread))
             (forge-bot--cell (alist-get 'effort thread))
             (forge-bot--cell (forge-bot--cache-rate (alist-get 'cache thread)))
             (forge-bot--cell
              (when-let* ((percent (alist-get 'context_percent thread)))
                (format "%.1f%%" percent)))
             (forge-bot--cell (alist-get 'queued thread))
             (forge-bot--cell (alist-get 'runs thread))
             (forge-bot--cell (alist-get 'updated_at thread) 'shadow)
             (forge-bot--cell (forge-bot--result (alist-get 'last_success thread))))))
    (alist-get 'threads data))))

(defun forge-bot--usage-cells (model usage)
  (list (forge-bot--cell model 'forge-bot-identifier)
        (forge-bot--cell (alist-get 'runs usage))
        (forge-bot--cell (alist-get 'reported_runs usage))
        (forge-bot--cell (alist-get 'prompt_tokens usage))
        (forge-bot--cell (alist-get 'cached_tokens usage))
        (forge-bot--cell (forge-bot--cache-rate usage) 'bold)))

(defun forge-bot--statistics-table (data)
  (let* ((group (intern forge-bot--argument))
         (columns [("Model" 24 t) ("Runs" 8 nil :right-align t)
                   ("With usage" 12 nil :right-align t)
                   ("Prompt tokens" 16 nil :right-align t)
                   ("Cached tokens" 16 nil :right-align t)
                   ("Cache hit" 10 nil :right-align t)]))
    (list
     (pcase group
       ('models columns)
       ('repositories (vconcat [("Repository" 34 t)] columns))
       ('threads (vconcat [("Thread" 49 t)] columns)))
     (mapcar
      (lambda (row)
        (if (eq group 'models)
            (list (list (car row)) (vconcat (forge-bot--usage-cells (car row) (cadr row))))
          (let ((model (alist-get 'model row)))
            (list (list (alist-get 'key row) (alist-get 'location row) model)
                  (vconcat
                   (list (forge-bot--cell (alist-get 'key row) 'bold))
                   (forge-bot--usage-cells model row))))))
      (alist-get group data)))))

(defun forge-bot--notifications-table (data)
  (list [("Received" 25 t) ("From" 17 t) ("Repository" 30 t) ("Message" 60 t)]
        (mapcar
         (lambda (item)
           (list (list (alist-get 'id item) (alist-get 'location item)
                       (alist-get 'generation item))
                 (vector (forge-bot--cell (alist-get 'created_at item) 'shadow)
                         (forge-bot--cell (alist-get 'author item) 'bold)
                         (forge-bot--cell (alist-get 'repository item) 'forge-bot-identifier)
                         (forge-bot--cell (alist-get 'message item)))))
         (reverse (alist-get 'notifications data)))))

(defun forge-bot--view-summary ()
  "Return a compact context line without displacing sortable column headers."
  (let ((name (pcase forge-bot--view
                ('status
                 (let ((states (mapcar (lambda (row) (alist-get 'state row))
                                       (alist-get 'threads forge-bot--snapshot))))
                   (format "%s · %d running · %d queued · %d zombie · %d idle"
                           (if (string-empty-p (or forge-bot--argument ""))
                               "Status" "Filtered status")
                           (cl-count "running" states :test #'equal)
                           (cl-count "queued" states :test #'equal)
                           (cl-count "zombie" states :test #'equal)
                           (cl-count "idle" states :test #'equal))))
                ('statistics (concat "Statistics · " forge-bot--argument))
                ('notifications (concat "Inbox · " (forge-bot--cell forge-bot--argument)))
                ('details "Run history")
                ('role "Roles")
                ('admin "Administration")))
        (keys (pcase forge-bot--view
                ('status "RET Runs   f Filter")
                ('statistics (if (equal forge-bot--argument "threads")
                                 "RET Runs   f Group" "f Group"))
                ('notifications "RET Open   f Recipient")
                ('details "b Open thread")
                ('admin "TAB Next action   f Repository")
                ('role "s Status"))))
    (concat " " name "    " keys "   g Refresh   q Quit")))

(defun forge-bot--heading (text &optional face)
  (insert (propertize text 'face (or face 'forge-bot-heading)) "\n"))

(defun forge-bot--field (name value)
  (insert (propertize (format "%-10s" name) 'face 'shadow)
          (forge-bot--cell value) "\n"))

(defun forge-bot--button (label action &rest arguments)
  (insert-text-button label 'follow-link t
                      'face (if (eq action #'forge-bot--terminate)
                                '(error forge-bot-action) 'forge-bot-action)
                      'action (lambda (_) (apply action arguments))))

(defun forge-bot--details-page (data)
  (let ((thread (alist-get 'thread data))
        (runs (alist-get 'runs data)))
    (forge-bot--heading (forge-bot--thread-name thread) 'forge-bot-title)
    (insert (forge-bot--state (alist-get 'state thread))
            (format "  ·  %d %s    " (length runs) (if (= (length runs) 1) "run" "runs")))
    (forge-bot--button "Open forge thread" #'forge-bot-browse)
    (insert "\n\n")
    (unless runs (insert (propertize "No runs recorded yet.\n" 'face 'shadow)))
    (cl-loop for run in (reverse runs)
             for number downfrom (length runs)
             do
             (insert (propertize (format "Run %d · %s" number (alist-get 'agent run))
                                 'face 'forge-bot-heading)
                     "  ·  " (or (forge-bot--result (alist-get 'success run))
                                 (if (alist-get 'finished_at run) "Finished"
                                   (propertize "Running" 'face 'forge-bot-running)))
                     "\n")
             (forge-bot--field "Started" (alist-get 'started_at run))
             (forge-bot--field "Finished" (alist-get 'finished_at run))
             (forge-bot--field "Model" (alist-get 'model run))
             (forge-bot--field "Effort" (alist-get 'effort run))
             (when-let* ((cache (alist-get 'cache run)))
               (forge-bot--field "Cache" (format "%s (%d / %d prompt tokens)"
                                                (or (forge-bot--cache-rate cache) "—")
                                                (alist-get 'cached_tokens cache)
                                                (alist-get 'prompt_tokens cache))))
             (insert "\n")
             (forge-bot--heading "Request" 'bold)
             (insert (or (alist-get 'message run) "Unavailable for this run.") "\n\n")
             (forge-bot--heading "Result" 'bold)
             (insert (or (alist-get 'summary run) "No result yet.") "\n\n")
             (when (and (= number (length runs)) (null (alist-get 'finished_at run)))
               (let ((output (alist-get 'live_output data)))
                 (forge-bot--heading "Live output" 'bold)
                 (insert (if (and output (not (string-empty-p output))) output
                           (propertize "Waiting for agent output." 'face 'shadow))
                         "\n\n"))))))

(defun forge-bot--role-page (data)
  (forge-bot--heading "Role prompt templates" 'forge-bot-title)
  (insert (propertize "These examples use Forgejo comments. Values in braces are placeholders.\n"
                      'face 'shadow))
  (dolist (role (alist-get 'roles data))
    (insert "\n")
    (forge-bot--heading (alist-get 'name role))
    (insert (alist-get 'description role) "\n")
    (when-let* ((prompt (alist-get 'prompt role)))
      (insert "\n")
      (forge-bot--heading "Initial prompt" 'bold)
      (insert prompt "\n\n")
      (forge-bot--heading "Follow-up comment during a run" 'bold)
      (insert (alist-get 'follow_up role) "\n"))))

(defun forge-bot--render ()
  (let ((inhibit-read-only t)
        (data forge-bot--snapshot))
    (setq header-line-format nil
          forge-bot--view-line (forge-bot--view-summary))
    ;; Keep an existing tab line, including the user's buffer tabs.
    (unless tab-line-format
      (setq-local tab-line-format '("" forge-bot--view-line)))
    (if (derived-mode-p 'forge-bot-table-mode)
        (pcase-let ((`(,columns ,rows)
                     (pcase forge-bot--view
                       ('status (forge-bot--status-table data))
                       ('statistics (forge-bot--statistics-table data))
                       ('notifications (forge-bot--notifications-table data)))))
          (unless (equal tabulated-list-format columns)
            (setq tabulated-list-sort-key nil))
          (setq tabulated-list-format columns tabulated-list-entries rows)
          (tabulated-list-init-header)
          (tabulated-list-print t)
          (unless rows
            (insert
             (propertize
              (pcase forge-bot--view
                ('status (if (string-empty-p (or forge-bot--argument ""))
                             "No threads yet.\n" "No matching threads.\n"))
                ('statistics "No runs recorded yet.\n")
                ('notifications "No notifications for this recipient.\n"))
              'face 'shadow)))
          ;; Printing collapses the overlay.  Timer callbacks don't run
          ;; post-command-hook, and a background refresh must not take
          ;; the selected window's non-sticky highlight.
          (when (and hl-line-mode
                     (or hl-line-sticky-flag (eq (current-buffer) (window-buffer))))
            (hl-line-highlight)))
      (let ((position (point)))
        (erase-buffer)
        (pcase forge-bot--view
          ('details (forge-bot--details-page data))
          ('role (forge-bot--role-page data))
          ('admin (forge-bot--admin-page data)))
        (goto-char (min position (point-max)))))))

(defun forge-bot--admin-action (path payload message)
  (forge-bot--cancel-request)
  (forge-bot--request (concat "/admin/" path) payload)
  (message "%s" message)
  (forge-bot-refresh))

(defun forge-bot--reset-cooldown (agent)
  (forge-bot--admin-action "reset-cooldown" `((agent . ,agent))
                           (format "Cooldown reset for %s" agent)))

(defun forge-bot--move-agent (agent offset)
  (let* ((ranking (mapcar (lambda (row) (alist-get 'name row))
                          (seq-filter (lambda (row) (alist-get 'priority row))
                                      (alist-get 'agents forge-bot--snapshot))))
         (index (cl-position agent ranking :test #'equal))
         (target (+ index offset)))
    (cl-rotatef (nth index ranking) (nth target ranking))
    (forge-bot--admin-action "agent-ranking" `((agents . ,(vconcat ranking)))
                             "Agent ranking saved")))

(defun forge-bot--terminate (thread)
  (let* ((state (alist-get 'state thread))
         (queued (equal state "queued"))
         (prompt (if queued "Cancel all queued mentions for %s? "
                   "Terminate the active run for %s? ")))
    (when (yes-or-no-p (format prompt (forge-bot--thread-name thread)))
      (forge-bot--admin-action
       "terminate-thread" `((key . ,(alist-get 'key thread)) (state . ,state))
       (if queued "Queued mentions cancelled" "Active run terminated")))))

(defun forge-bot--reset-settings (id)
  (let ((repository forge-bot--argument))
    (when (yes-or-no-p (format "Restore defaults for %s%s? " id
                              (if (string-empty-p repository) ""
                                (concat " in " repository))))
      (forge-bot--admin-action
       "agent-settings"
       `((user . ,id) (repository . ,repository) (agent . "")
         (model . "") (effort . "") (reset . t))
       (format "Defaults restored for %s" id)))))

(defconst forge-bot--custom-model "Custom model…"
  "Completion entry for a model ID outside the agent's catalog.")

(defun forge-bot--choice (prompt options default-label current &optional custom)
  "Read a choice for PROMPT from OPTIONS.
DEFAULT-LABEL restores the default, CURRENT is the current value, and
CUSTOM adds a `forge-bot--custom-model' entry that asks for a model ID."
  (let* ((choices (append (list default-label) options
                          (when custom (list forge-bot--custom-model))))
         (choice (completing-read prompt choices nil (not custom)
                                  nil nil (or current default-label))))
    (cond
     ((equal choice default-label) "")
     ((and custom (equal choice forge-bot--custom-model))
      (string-trim (read-string "Enter the model ID accepted by this agent: ")))
     (t choice))))

(defun forge-bot--default-model (user agent)
  (when (equal agent (alist-get 'configured_agent user))
    (alist-get 'configured_model user)))

(defun forge-bot--edit-settings (user agents)
  (let* ((id (alist-get 'id user))
         (repository forge-bot--argument)
         (current (alist-get 'agent user))
         (configured (alist-get 'default_agent user))
         (agent (forge-bot--choice
                 "Adapter: " (mapcar (lambda (row) (alist-get 'name row)) agents)
                 (format "Default (%s)" configured) current))
         (effective (if (string-empty-p agent) configured agent))
         (unchanged (equal effective (or current configured)))
         ;; A save replaces all overrides, including the web-only Fast mode.
         (fast-mode (and unchanged (member effective '("codex" "pi-rpc")) (assq 'fast_mode user)))
         (catalog (condition-case error
                      (forge-bot--request "/admin/agent-models"
                                          `((user . ,id) (repository . ,repository)
                                            (agent . ,agent)))
                    (error (message "%s. You can enter a model ID manually."
                                    (error-message-string error))
                           nil)))
         (known (delete-dups (append (alist-get 'models catalog)
                                    (when unchanged (copy-sequence (alist-get 'models user))))))
         (default-model (forge-bot--default-model user effective))
         (model (forge-bot--choice
                 "Model ID: " known
                 (if default-model (format "Default (%s)" default-model) "Agent default")
                 (and unchanged (alist-get 'model user)) t))
         (effective-model (if (string-empty-p model) default-model model))
         (levels (alist-get 'effort_levels
                            (seq-find (lambda (row) (equal effective (alist-get 'name row)))
                                      agents)))
         (advertised (and effective-model
                          (assoc (intern effective-model) (alist-get 'reasoning_efforts catalog))))
         (efforts (if advertised (seq-intersection levels (cdr advertised)) levels))
         (effort (if efforts
                     (forge-bot--choice "Reasoning effort: " efforts "Agent default"
                                        (let ((saved (alist-get 'effort user)))
                                          (when (and unchanged (member saved efforts))
                                            saved)))
                   "")))
    (when (yes-or-no-p (format "Save settings for %s (%s)? " id
                              (if (string-empty-p repository) "bot-wide" repository)))
      (forge-bot--admin-action
       "agent-settings"
       `((user . ,id) (repository . ,repository) (agent . ,agent)
         (model . ,model) (effort . ,effort)
         ,@(when fast-mode (list fast-mode)))
       (format "Settings saved for %s" id)))))

(defun forge-bot--create-user (&optional setup-error)
  "Create a reviewer on Forgejo and optionally on the Linux host, or report SETUP-ERROR."
  (when setup-error
    (user-error "%s" setup-error))
  (let* ((login (read-string "New Forgejo login: "))
         (email (read-string "Forgejo email: "))
         (host (read-string "New Linux username (blank for Forgejo only): "))
         (forge-bot-request-timeout (max 45 forge-bot-request-timeout)))
    (when (yes-or-no-p (if (string-empty-p host)
                      (format "Create Forgejo user %s only? " login)
                    (format "Create Forgejo user %s and Linux user %s? " login host)))
      (forge-bot--cancel-request)
      (let* ((response (forge-bot--request
                        "/admin/users"
                        `((login . ,login) (email . ,email) (host_user . ,host))))
             (config (alist-get 'config response)))
        (unless config
          (user-error "No configuration returned. Check the requested accounts before retrying"))
        ;; Keep the token out of *Messages* and discard it on quit.
        (pop-to-buffer (generate-new-buffer "*forge-bot reviewer configuration*"))
        (when (string-empty-p host)
          (insert "Set host_user to an existing non-root Linux username. "))
        (insert "Copy this block to your private TOML file and grant repository access "
                "before restarting forge-bot. Press q to discard the token.\n\n"
                config)
        (goto-char (point-min))
        (special-mode)
        (use-local-map (copy-keymap (current-local-map)))
        (local-set-key (kbd "q") (lambda () (interactive) (quit-window t)))))))

(defun forge-bot--admin-page (data)
  (let ((repository (alist-get 'repository data))
        (agents (alist-get 'agents data))
        (users (alist-get 'users data))
        (threads (alist-get 'threads data))
        (scope-error (alist-get 'scope_error data)))
    (forge-bot--heading (if (string-empty-p repository)
                            "Agent administration · Bot-wide"
                          (format "Agent administration · %s" repository))
                        'forge-bot-title)
    (forge-bot--button "Choose repository" #'forge-bot-filter)
    (insert "\n\n")
    (if scope-error
        (progn
          (insert (propertize scope-error 'face 'error) "\n\n")
          (dolist (id (alist-get 'recovery_users data))
            (insert id "    ")
            (forge-bot--button "Use bot defaults" #'forge-bot--reset-settings id)
            (insert "\n")))
      (insert (alist-get 'capacity data) "\n\n")
      (forge-bot--heading "Agents in automatic selection order")
      (let ((ranked (seq-count (lambda (row) (alist-get 'priority row)) agents)))
        (dolist (row agents)
          (let ((agent (alist-get 'name row))
                (availability (alist-get 'availability row))
                (priority (alist-get 'priority row)))
            (insert (propertize (format "%-12s " agent) 'face 'forge-bot-identifier)
                    (forge-bot--cell availability
                                     (if (equal availability "Available") 'success 'warning))
                    "    ")
            (forge-bot--button "Reset cooldown" #'forge-bot--reset-cooldown agent)
            (if priority
                (progn
                  (when (> priority 1)
                    (insert "    ")
                    (forge-bot--button "Move up" #'forge-bot--move-agent agent -1))
                  (when (< priority ranked)
                    (insert "    ")
                    (forge-bot--button "Move down" #'forge-bot--move-agent agent 1)))
              (insert "    Outside automatic selection"))
            (insert "\n"))))
      (insert "\n")
      (forge-bot--heading "Running and queued threads")
      (unless threads (insert "No running or queued threads.\n"))
      (dolist (thread threads)
        (forge-bot--button (forge-bot--thread-name thread)
                           #'forge-bot--open-view 'details (alist-get 'key thread))
        (let ((queued (equal (alist-get 'state thread) "queued")))
          (insert (format "    %s    %s    %s    " (alist-get 'agent thread)
                          (forge-bot--cell (alist-get 'worker thread))
                          (if queued (format "Queued (%s)" (alist-get 'queued thread))
                            (forge-bot--cell (alist-get 'running_since thread)))))
          (forge-bot--button (if queued "Cancel queue" "Terminate run")
                             #'forge-bot--terminate thread))
        (insert "\n"))
      (insert "\n")
      (forge-bot--heading "Agent user settings")
      (forge-bot--button "Create agent user" #'forge-bot--create-user
                         (or (alist-get 'provisioning_error data)
                             (unless (eq t (alist-get 'provisioning data))
                               "Check agent user provisioning in the server configuration")))
      (insert (propertize "    Bot-wide reviewer, active after restart\n" 'face 'shadow))
      (unless users (insert "No configured agent users.\n"))
      (dolist (user users)
        (let ((id (alist-get 'id user))
              (agent (or (alist-get 'agent user) (alist-get 'default_agent user))))
          (insert "\n" (propertize id 'face 'forge-bot-identifier) "  ·  " agent "\n")
          (forge-bot--field "Model" (or (alist-get 'model user)
                                        (forge-bot--default-model user agent) "default"))
          (forge-bot--field "Effort" (or (alist-get 'effort user) "default"))
          (forge-bot--button "Edit settings" #'forge-bot--edit-settings user agents)
          (insert "    ")
          (forge-bot--button (if (string-empty-p repository) "Restore defaults" "Use bot defaults")
                             #'forge-bot--reset-settings id)
          (insert "\n"))))))

;;; Forge post completion

(defcustom forge-bot-mention-models nil
  "Additional model IDs to offer for explicit --model= arguments in Forge posts."
  :type '(repeat string))

(defun forge-bot--post-models (agent)
  "Return local model IDs and public suggestions for AGENT, or all agents if nil."
  (let ((models (alist-get 'models_by_agent forge-bot--snapshot)))
    (delete-dups
     (append forge-bot-mention-models
             (when (proper-list-p models)
               (cl-loop for entry in models
                        when (and (consp entry) (symbolp (car entry))
                                  (or (null agent) (equal agent (symbol-name (car entry))))
                                  (proper-list-p (cdr entry)))
                        append (seq-filter #'stringp (cdr entry))))
             nil))))

(defun forge-bot--post-options (previous prefix)
  "Return launch options for PREFIX after PREVIOUS tokens."
  (let ((levels (alist-get 'effort_levels forge-bot--snapshot))
        (case-fold-search nil)
        agent used)
    (when (cl-every
           (lambda (token)
             (cond
              ((string-match-p (rx bos "--agent=" (+ (any alnum "_-")) eos) token)
               (setq agent (string-remove-prefix "--agent=" token)))
              ((string-match-p (rx bos "--model=" (+ nonl) eos) token)
               (push 'model used))
              ((and (string-prefix-p "--effort=" token)
                    (member (string-remove-prefix "--effort=" token) levels))
               (push 'effort used))))
           previous)
      (append
       (unless agent
         (mapcar (lambda (name) (concat "--agent=" name))
                 (alist-get 'agents forge-bot--snapshot)))
       (unless (memq 'model used)
         ;; Completing the flag alone must leave the model choice open.
         (if (string-prefix-p "--model=" prefix)
             (mapcar (lambda (id) (concat "--model=" id))
                     (forge-bot--post-models agent))
           '("--model=")))
       (unless (memq 'effort used)
         (mapcar (lambda (level) (concat "--effort=" level)) levels))))))

(defun forge-bot-completion-at-point ()
  "Complete agent mentions and their leading launch options in Forge posts."
  (when-let* ((mentions (or (alist-get 'mentions forge-bot--snapshot)
                            (when-let* ((trigger (alist-get 'mention forge-bot--snapshot)))
                              (list trigger)))))
    (save-excursion
      (save-match-data
        (let ((end (point)))
          (when (re-search-backward
                 (rx (or bol (not (any alnum "_.-"))) (group "@" (* (any alnum "_.-"))))
                 (line-beginning-position) t)
            (let ((after (match-end 1)))
              (cond
               ((= after end)
                (list (match-beginning 1) end mentions :exclusive 'no))
               ((and (member-ignore-case (match-string-no-properties 1) mentions)
                     (memq (char-after after) '(?\s ?\t)))
                (goto-char end)
                (skip-chars-backward "^ \t" after)
                (when (or (= (point) end) (eq (char-after) ?-))
                  (when-let* ((tokens (buffer-substring-no-properties after (point)))
                              (prefix (buffer-substring-no-properties (point) end))
                              (options (forge-bot--post-options
                                        (split-string tokens "[ \t]+" t) prefix)))
                    (list (point) end options :exclusive 'no))))))))))))

(defun forge-bot--post-hint ()
  "Preview choices without inserting a mention on the user's behalf."
  (when (memq (char-before) '(?@ ?- ?=))
    (when-let* ((data (forge-bot-completion-at-point))
                (prefix (buffer-substring-no-properties (car data) (point)))
                (choices (all-completions prefix (nth 2 data))))
      (let ((message-log-max nil))
        (message "%s" (mapconcat #'identity choices "  "))))))

(defun forge-bot--valid-post-summary-p (data)
  "Check the JSON object and candidate types before installing post completion."
  (and (proper-list-p data)
       (cl-every (lambda (entry) (and (consp entry) (symbolp (car entry)))) data)
       (or (alist-get 'mentions data) (stringp (alist-get 'mention data)))
       (cl-every (lambda (key)
                   (let ((values (alist-get key data)))
                     (and (proper-list-p values) (cl-every #'stringp values))))
                 '(mentions agents effort_levels))))

(defun forge-bot--setup-post ()
  "Load public completion data once for this Forge post."
  (add-hook 'completion-at-point-functions #'forge-bot-completion-at-point nil t)
  (add-hook 'post-self-insert-hook #'forge-bot--post-hint nil t)
  (add-hook 'kill-buffer-hook #'forge-bot--cancel-request nil t)
  (add-hook 'change-major-mode-hook #'forge-bot--cancel-request nil t)
  ;; A missing or offline dashboard should never interfere with editing.
  (when-let* ((server (ignore-errors (forge-bot--base-url forge-bot-url))))
    (setq forge-bot--server server)
    (forge-bot--fetch-snapshot
     "/"
     (lambda ()
       (unless (forge-bot--valid-post-summary-p forge-bot--snapshot)
         (setq forge-bot--snapshot nil))
       ;; The user may already have typed @ while the request was in flight.
       (when (eq (current-buffer) (window-buffer))
         (forge-bot--post-hint)))
     #'ignore)))

(with-eval-after-load 'forge-post
  (add-hook 'forge-post-mode-hook #'forge-bot--setup-post))

(provide 'forge-bot)
;;; forge-bot.el ends here
