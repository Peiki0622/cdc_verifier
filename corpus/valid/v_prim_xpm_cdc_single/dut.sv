(* blackbox *)
module xpm_cdc_single #(
    parameter int DEST_SYNC_FF = 4,
    parameter int SRC_INPUT_REG = 0
) (
    input  logic src_clk,
    input  logic src_in,
    input  logic dest_clk,
    output logic dest_out
);
endmodule

module v_prim_xpm_cdc_single (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;
    end

    logic synced;
    xpm_cdc_single #(
        .DEST_SYNC_FF(3),
        .SRC_INPUT_REG(0)
    ) u_sync (
        .src_clk (clk_a),
        .src_in  (src_q),
        .dest_clk(clk_b),
        .dest_out(synced)
    );

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) q_out <= 1'b0;
        else        q_out <= synced;
    end
endmodule
