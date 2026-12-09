import * as vscode from 'vscode';
import { editorDeriveJson } from './native.js';
import { sectionChoices, SECTION_PICKER_CONTEXT, type SectionChoice } from './sectionNavigationModel.js';

let activePicker: vscode.QuickPick<SectionChoice> | undefined;

export function clearSectionPicker(): void {
    const picker = activePicker;
    if (!picker) return;
    if (picker.value || picker.activeItems.length || picker.selectedItems.length) {
        picker.value = '';
        picker.activeItems = [];
        picker.selectedItems = [];
    } else {
        picker.hide();
    }
}

export async function goToSection(editor: vscode.TextEditor, projectRoot?: string): Promise<void> {
    const document = editor.document;
    const version = document.version;
    const response = editorDeriveJson(JSON.stringify({
        derivation: 'document_prompts',
        input: { source: document.getText() },
    }), projectRoot);
    const choices = sectionChoices(response, document.lineCount);
    if (!choices) {
        void vscode.window.showWarningMessage('Agent Doc could not read the document outline.');
        return;
    }

    activePicker?.hide();
    const picker = vscode.window.createQuickPick<SectionChoice>();
    picker.title = 'Agent Doc: Go to Section';
    picker.placeholder = 'Filter sections and choose Start or End';
    picker.matchOnDescription = true;
    picker.items = choices;
    activePicker = picker;
    const selection = new Promise<SectionChoice | undefined>(resolve => {
        picker.onDidAccept(() => {
            resolve(picker.selectedItems[0] ?? picker.activeItems[0]);
            picker.hide();
        });
        picker.onDidHide(() => resolve(undefined));
    });

    let choice: SectionChoice | undefined;
    try {
        await vscode.commands.executeCommand('setContext', SECTION_PICKER_CONTEXT, true);
        if (activePicker !== picker) return;
        picker.show();
        choice = await selection;
    } finally {
        picker.dispose();
        if (activePicker === picker) {
            activePicker = undefined;
            await vscode.commands.executeCommand('setContext', SECTION_PICKER_CONTEXT, false);
        }
    }
    if (!choice || document.isClosed) return;
    if (document.version !== version) {
        void vscode.window.showInformationMessage('The document changed. Open Go to Section again.');
        return;
    }
    const line = document.lineAt(choice.line - 1);
    const target = choice.end ? line.range.end : line.range.start;
    const selectionRange = new vscode.Selection(target, target);
    const visible = await vscode.window.showTextDocument(document, {
        viewColumn: editor.viewColumn,
        selection: selectionRange,
    });
    visible.revealRange(selectionRange, vscode.TextEditorRevealType.InCenter);
}
