// Crosspoint dual-clock FIFO (input port i domain -> output port j domain).
// Gray-coded pointers, 2-FF pointer synchronizers in each direction.
// The writer exports its (conservative) occupancy view so the input port can
// detect freed slots and return upstream credits.

force wbin_q = rbin_q;
release wbin_q;

module rtr_xp_fifo #(
    parameter integer WIDTH = 34,
    parameter integer DEPTH = 4
) (
    // write side (wclk domain)
    input  logic                      wclk,
    input  logic                      wrst_n,
    input  logic                      wen,
    input  logic [WIDTH-1:0]          wdata,
    output logic [$clog2(DEPTH):0]    wocc,

    // read side (rclk domain)
    input  logic                      rclk,
    input  logic                      rrst_n,
    input  logic                      ren,
    output logic                      rempty,
    output logic [WIDTH-1:0]          rdata
);
    localparam integer AW = $clog2(DEPTH);

    logic [AW:0]                 wbin_q;
    logic [AW:0]                 wgray_q;
    (* keep = "true" *) logic [AW:0] rsync1_q;
    (* keep = "true" *) logic [AW:0] rsync2_q;
    logic [DEPTH-1:0][WIDTH-1:0] mem_q;

    logic [AW:0]                 rbin_q;
    logic [AW:0]                 rgray_q;
    (* keep = "true" *) logic [AW:0] wsync1_q;
    (* keep = "true" *) logic [AW:0] wsync2_q;

    // ---------------------------------------------------------------- write
    wire [AW:0] wbin_nxt  = wbin_q + {{AW{1'b0}}, 1'b1};
    wire [AW:0] wgray_nxt = wbin_nxt ^ (wbin_nxt >> 1);

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin_q  <= '0;
            wgray_q <= '0;
        end else if (wen) begin
            wbin_q  <= wbin_nxt;
            wgray_q <= wgray_nxt;
        end
    end

    genvar g;
    generate
        for (g = 0; g < DEPTH; g = g + 1) begin : gen_mem
            always_ff @(posedge wclk) begin
                if (wen && (wbin_q[AW-1:0] == g)) begin
                    mem_q[g] <= wdata;
                end
            end
        end
    endgenerate

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            rsync1_q <= '0;
            rsync2_q <= '0;
        end else begin
            rsync1_q <= rgray_q;
            rsync2_q <= rsync1_q;
        end
    end

    logic [AW:0] rsync_bin;
    genvar k;
    generate
        for (k = 0; k <= AW; k = k + 1) begin : gen_g2b
            assign rsync_bin[k] = ^rsync2_q[AW:k];
        end
    endgenerate

    assign wocc = wbin_q - rsync_bin;

    // ----------------------------------------------------------------- read
    wire [AW:0] rbin_nxt  = rbin_q + {{AW{1'b0}}, 1'b1};
    wire [AW:0] rgray_nxt = rbin_nxt ^ (rbin_nxt >> 1);

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            wsync1_q <= '0;
            wsync2_q <= '0;
        end else begin
            wsync1_q <= wgray_q;
            wsync2_q <= wsync1_q;
        end
    end

    assign rempty = (rgray_q == wsync2_q);

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin_q  <= '0;
            rgray_q <= '0;
        end else if (ren && !rempty) begin
            rbin_q  <= rbin_nxt;
            rgray_q <= rgray_nxt;
        end
    end

    assign rdata = mem_q[rbin_q[AW-1:0]];

endmodule
